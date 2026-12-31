from __future__ import annotations

import asyncio
import importlib.util
import io
import json
import os
import sys
import tarfile
import types
import unittest
from datetime import datetime, timezone
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import ANY, AsyncMock, MagicMock, patch

from pydantic import ValidationError
import yaml


SERVER_PATH = Path(__file__).resolve().parents[1] / "server.py"
SERVER_DIR = SERVER_PATH.parent
if str(SERVER_DIR) not in sys.path:
    sys.path.insert(0, str(SERVER_DIR))


def _install_boxlite_stub() -> None:
    if "boxlite" in sys.modules:
        return

    module = types.ModuleType("boxlite")

    class _Noop:
        def __init__(self, *args, **kwargs):
            pass

    class _KwargsRecorder:
        def __init__(self, **kwargs):
            self.kwargs = kwargs

    # BoxOptions does NOT get the permissive stub. The real thing is PyBoxOptions,
    # whose #[pyo3(signature = (...))] enumerates every accepted keyword and has
    # no **kwargs catch-all — so a name the SDK does not declare is a TypeError
    # at the call site, not a silently ignored kwarg. A `**kwargs` stub here
    # cannot see that, which is exactly how build_box_options came to forward a
    # `tty` the SDK had no parameter for.
    #
    # Keep this list in sync with the signature in sdks/python/src/options.rs.
    _BOX_OPTIONS_KWARGS = frozenset(
        {
            "image",
            "rootfs_path",
            "cpus",
            "memory_mib",
            "disk_size_gb",
            "working_dir",
            "env",
            "volumes",
            "network",
            "ports",
            "auto_remove",
            "auto_stop",
            "auto_delete",
            "auto_resume",
            "detach",
            "entrypoint",
            "cmd",
            "user",
            "tty",
            "advanced",
            "secrets",
        }
    )

    class _BoxOptions:
        def __init__(self, **kwargs):
            unknown = sorted(set(kwargs) - _BOX_OPTIONS_KWARGS)
            if unknown:
                raise TypeError(
                    f"BoxOptions() got an unexpected keyword argument {unknown[0]!r}"
                )
            self.kwargs = kwargs

    class _ImageRegistry:
        def __init__(self, host, transport="https", skip_verify=False, search=False, **kwargs):
            self.host = host
            self.transport = transport
            self.skip_verify = skip_verify
            self.search = search

    class _Options:
        def __init__(self, home_dir=None, image_registries=None):
            registries = list(image_registries or [])
            for item in registries:
                if not isinstance(item, _ImageRegistry):
                    raise TypeError(
                        f"image_registries items must be ImageRegistry, got {type(item).__name__}"
                    )
            self.home_dir = home_dir
            self.image_registries = registries

    module.Boxlite = _Noop
    module.Options = _Options
    module.ImageRegistry = _ImageRegistry
    module.BoxOptions = _BoxOptions
    module.AdvancedBoxOptions = _KwargsRecorder
    module.ContainerCapabilities = _KwargsRecorder
    module.NetworkRateLimit = _KwargsRecorder
    module.CloneOptions = _Noop
    module.ExportOptions = _Noop
    module.SnapshotOptions = _Noop
    module.CopyOptions = _Noop
    sys.modules["boxlite"] = module


_install_boxlite_stub()

SPEC = importlib.util.spec_from_file_location("reference_server_app", SERVER_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"Failed to load server module spec from {SERVER_PATH}")
SERVER = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = SERVER
SPEC.loader.exec_module(SERVER)


def _make_box_info(box_id: str, *, name: str = "test-box", status: str = "created"):
    return SimpleNamespace(
        id=box_id,
        name=name,
        state=SimpleNamespace(status=status, pid=12345, exit_code=None),
        created_at="2026-02-22T00:00:00+00:00",
        image="alpine:latest",
        cpus=2,
        memory_mib=512,
        privileged=None,
        network_rate_limit=None,
    )


def _make_box_handle(box_id: str, *, name: str = "test-box"):
    info = _make_box_info(box_id, name=name)
    handle = SimpleNamespace(id=box_id, info=AsyncMock(return_value=info))
    handle.start = AsyncMock()
    handle.stop = AsyncMock()
    handle.clone_box = AsyncMock()
    return handle


class _DummyRequest:
    def __init__(self, payload: bytes):
        self._payload = payload

    async def body(self) -> bytes:
        return self._payload


class NetworkPolicyTests(unittest.TestCase):
    def test_rejects_rules_that_the_reference_backend_cannot_apply(self):
        ordinary = ["example.org"] * 10
        self.assertEqual(SERVER.NetworkSpec(mode="enabled", allow_net=ordinary).allow_net, ordinary)
        for fields in (
            {"allow_net": ordinary + ["other.example"]},
            {"allow_net": ["example.org:443"]},
            {"allow_net": ["2001:db8::1"]},
            {"deny_net": ["example.org"]},
            {"deny_net": []},
        ):
            with self.subTest(fields=fields), self.assertRaises(ValidationError):
                SERVER.NetworkSpec(mode="enabled", **fields)


class HandleCacheTests(unittest.IsolatedAsyncioTestCase):
    async def test_outbound_conditions_rejected_before_lookup(self):
        from starlette.requests import Request

        for name in (b"if-match", b"x-boxlite-outbound-revision"):
            for values in ([b""], [b"*"], [b"old"], [b"old", b"new"]):
                with self.subTest(name=name, values=values):
                    request = Request({"type": "http", "headers": [(name, v) for v in values]})
                    with patch.object(SERVER, "get_box_or_404", new_callable=AsyncMock) as lookup:
                        response = await SERVER.set_outbound_network(
                            "default", "box1", SERVER.NetworkSpec(mode="enabled"), request=request
                        )
                        self.assertEqual(response.status_code, 400)
                        lookup.assert_not_called()

    def test_required_headers_reject_missing_null_empty(self):
        for extra in ({}, {"headers": None}, {"headers": {}}):
            with self.subTest(extra=extra), self.assertRaises(ValidationError):
                SERVER.SecretSpec.model_validate({"name": "x", "value": "token", "hosts": ["api.test.com"], **extra})

    def test_openapi_secret_headers_map(self):
        spec = yaml.safe_load((SERVER_DIR.parent / "box.openapi.yaml").read_text())
        secret = spec["components"]["schemas"]["SecretSpec"]
        headers = secret["properties"].get("headers", {})
        self.assertEqual(headers.get("type"), "object")
        self.assertEqual(headers.get("additionalProperties"), {"type": "string"})
        self.assertEqual(headers.get("minProperties"), 1)
        self.assertIn("headers", secret["required"])

    def test_build_box_options_forwards_secret_headers(self):
        templates = {"Authorization": "Bot {value}", "X-Key": "{value}"}
        request = SERVER.CreateBoxRequest.model_validate({"secrets": [{
            "name": "bot", "value": "token", "hosts": ["api.example.com"], "headers": templates,
        }]})
        with patch.object(SERVER.boxlite, "Secret", side_effect=lambda **kw: kw, create=True):
            options = SERVER.build_box_options(request)
        self.assertEqual(options.kwargs["secrets"][0].get("headers"), templates)

    def test_box_metadata_reports_known_privilege_and_omits_unknown(self) -> None:
        """The response preserves the native metadata's privilege knowledge."""
        for privileged in (False, True, None):
            with self.subTest(privileged=privileged):
                info = _make_box_info("box-privilege")
                info.privileged = privileged

                response = SERVER.box_info_to_dict(info)

                if privileged is None:
                    self.assertNotIn("privileged", response)
                else:
                    self.assertIs(response["privileged"], privileged)

    async def asyncSetUp(self) -> None:
        SERVER.state.runtime = None
        SERVER.state.server_config = None
        SERVER.state.runtime_config = None
        SERVER.state.active_executions = {}
        SERVER.state.active_boxes_by_id = {}
        SERVER.state.active_boxes_lock = asyncio.Lock()

    async def test_cache_is_keyed_by_id_only(self) -> None:
        handle = _make_box_handle("box-123", name="friendly-name")

        cached_id = await SERVER.cache_box_handle(handle)

        self.assertEqual(cached_id, "box-123")
        self.assertIn("box-123", SERVER.state.active_boxes_by_id)
        self.assertNotIn("friendly-name", SERVER.state.active_boxes_by_id)

    async def test_get_box_or_404_uses_cache_hit_before_runtime_get(self) -> None:
        handle = _make_box_handle("box-123")
        SERVER.state.active_boxes_by_id["box-123"] = handle
        runtime = SimpleNamespace(get=AsyncMock(side_effect=AssertionError("unexpected call")))
        SERVER.state.runtime = runtime

        resolved = await SERVER.get_box_or_404("box-123")

        self.assertIs(resolved, handle)
        runtime.get.assert_not_called()

    async def test_get_box_or_404_caches_runtime_lookup_result(self) -> None:
        handle = _make_box_handle("box-canonical")
        runtime = SimpleNamespace(get=AsyncMock(return_value=handle))
        SERVER.state.runtime = runtime

        resolved = await SERVER.get_box_or_404("friendly-name")

        self.assertIs(resolved, handle)
        runtime.get.assert_awaited_once_with("friendly-name")
        self.assertIs(SERVER.state.active_boxes_by_id["box-canonical"], handle)

    async def test_get_box_or_404_missing_returns_404(self) -> None:
        runtime = SimpleNamespace(get=AsyncMock(return_value=None))
        SERVER.state.runtime = runtime

        with self.assertRaises(SERVER.HTTPException) as ctx:
            await SERVER.get_box_or_404("missing-box")

        self.assertEqual(ctx.exception.status_code, 404)
        self.assertIn("box not found", ctx.exception.detail["error"]["message"])

    async def test_create_box_caches_handle(self) -> None:
        handle = _make_box_handle("box-create")
        runtime = SimpleNamespace(create=AsyncMock(return_value=handle))
        SERVER.state.runtime = runtime

        with patch.object(SERVER, "build_box_options", return_value=object()):
            response = await SERVER.create_box(
                "demo", SERVER.CreateBoxRequest(), _auth={}
            )

        payload = json.loads(response.body)
        self.assertEqual(response.status_code, 201)
        self.assertEqual(payload["box_id"], "box-create")
        self.assertIn("box-create", SERVER.state.active_boxes_by_id)

    def test_create_request_rejects_remote_port_publication(self) -> None:
        with self.assertRaises(ValidationError):
            SERVER.CreateBoxRequest.model_validate(
                {"ports": [{"guest_port": 3000}]}
            )

    def test_create_request_rejects_client_supplied_security_policy(self) -> None:
        # Sandbox security is the operator's policy, set server-side. A client
        # that could pick a preset would be choosing its own isolation level --
        # `development` turns jailer, seccomp and close_fds off. The field is
        # absent from the schema, and `extra="forbid"` turns any attempt into a
        # validation error. The Rust core (src/boxlite/src/rest/types.rs) and
        # `boxlite serve` (src/cli/src/commands/serve/types.rs) refuse it the
        # same way and for the same reason.
        for preset in ("development", "standard", "maximum"):
            with self.assertRaises(ValidationError):
                SERVER.CreateBoxRequest.model_validate({"security": preset})

    def test_create_request_carries_tty_to_box_options(self) -> None:
        # `boxlite serve` has implemented tty since it existed and the Rust
        # client sends it (rest/types.rs), but this server forbids unknown
        # fields — so `boxlite run -t` against it was a 422 until the field was
        # declared here and in openapi/box.openapi.yaml.
        request = SERVER.CreateBoxRequest.model_validate(
            {"image": "alpine:latest", "tty": True}
        )

        # No patching: the stub BoxOptions rejects a keyword the real
        # PyBoxOptions does not declare, so this crosses the boundary that
        # decides whether `boxlite run -t` works or raises TypeError.
        options = SERVER.build_box_options(request)

        self.assertEqual(options.kwargs.get("tty"), True)

    def test_create_request_omits_tty_when_not_asked_for(self) -> None:
        request = SERVER.CreateBoxRequest.model_validate({"image": "alpine:latest"})

        options = SERVER.build_box_options(request)

        self.assertNotIn("tty", options.kwargs)

    def test_dedicated_ports_route_is_removed(self) -> None:
        paths = {route.path for route in SERVER.app.routes}
        self.assertNotIn("/v1/{prefix}/boxes/{box_id}/ports", paths)

    def test_build_box_options_forwards_capability_policy(self) -> None:
        request = SERVER.CreateBoxRequest(
            advanced=SERVER.CreateBoxAdvancedOptions(
                capabilities=SERVER.ContainerCapabilities(
                    add=["SYS_ADMIN"],
                    drop=["CAP_NET_RAW"],
                )
            ),
        )

        capabilities = object()
        advanced = object()
        with (
            patch.object(
                SERVER.boxlite,
                "ContainerCapabilities",
                return_value=capabilities,
            ) as capabilities_constructor,
            patch.object(
                SERVER.boxlite,
                "AdvancedBoxOptions",
                return_value=advanced,
            ) as advanced_constructor,
            patch.object(
                SERVER.boxlite,
                "BoxOptions",
                return_value=object(),
            ) as constructor,
        ):
            SERVER.build_box_options(request)

        capabilities_constructor.assert_called_once_with(
            add=["SYS_ADMIN"],
            drop=["CAP_NET_RAW"],
        )
        advanced_constructor.assert_called_once_with(
            capabilities=capabilities,
            privileged=False,
            network_rate_limit=None,
        )
        constructor.assert_called_once_with(
            image="alpine:latest",
            advanced=advanced,
            detach=False,
        )

    def test_create_box_rejects_malformed_capability_policy(self) -> None:
        for capability in ("NET-ADMIN", "123", "ß"):
            with self.assertRaises(ValueError):
                SERVER.CreateBoxRequest(
                    advanced=SERVER.CreateBoxAdvancedOptions(
                        capabilities=SERVER.ContainerCapabilities(add=[capability])
                    )
                )

    async def test_clone_box_caches_cloned_handle(self) -> None:
        source = _make_box_handle("box-source")
        cloned = _make_box_handle("box-cloned")
        source.clone_box = AsyncMock(return_value=cloned)
        runtime = SimpleNamespace(get=AsyncMock(return_value=source))
        SERVER.state.runtime = runtime

        response = await SERVER.clone_box(
            "demo", "box-source", SERVER.CloneBoxRequest(name="copy"), _auth={}
        )

        payload = json.loads(response.body)
        self.assertEqual(response.status_code, 201)
        self.assertEqual(payload["box_id"], "box-cloned")
        self.assertIn("box-cloned", SERVER.state.active_boxes_by_id)
        source.clone_box.assert_awaited_once_with(name="copy", options=ANY)

    async def test_lifespan_wraps_image_registries_with_search_enabled(self) -> None:
        SERVER.state.runtime_config = SERVER.RuntimeConfig(
            home_dir="/tmp/boxlite-test",
            image_registries=["mirror.gcr.io", "docker.io"],
        )
        created: list[object] = []

        class _FakeRuntime:
            def __init__(self, options):
                created.append(options)

            async def shutdown(self, timeout=None):
                pass

        with patch.object(SERVER.boxlite, "Boxlite", _FakeRuntime):
            async with SERVER.lifespan(SERVER.app):
                pass

        self.assertEqual(len(created), 1)
        registries = created[0].image_registries
        self.assertEqual([r.host for r in registries], ["mirror.gcr.io", "docker.io"])
        self.assertTrue(all(r.search is True for r in registries))

    async def test_snapshot_create_uses_kw_args_and_handles_missing_guest_disk_bytes(self) -> None:
        handle = _make_box_handle("box-snap")
        snap_info = SimpleNamespace(
            id="snap-1",
            box_id="box-snap",
            name="s1",
            created_at=1_700_000_000,
            container_disk_bytes=4096,
            size_bytes=4096,
        )
        handle.snapshot = SimpleNamespace(create=AsyncMock(return_value=snap_info))
        SERVER.state.active_boxes_by_id["box-snap"] = handle

        response = await SERVER.create_snapshot(
            "demo", "box-snap", SERVER.CreateSnapshotRequest(name="s1"), _auth={}
        )

        payload = json.loads(response.body)
        self.assertEqual(response.status_code, 201)
        self.assertEqual(payload["name"], "s1")
        self.assertEqual(payload["guest_disk_bytes"], 0)
        handle.snapshot.create.assert_awaited_once_with(name="s1", options=ANY)

    async def test_export_box_uses_kw_args(self) -> None:
        handle = _make_box_handle("box-export")

        async def _export(*, dest, options=None):
            archive_path = os.path.join(dest, "box.boxlite")
            with open(archive_path, "wb") as f:
                f.write(b"archive-bytes")
            return archive_path

        handle.export = AsyncMock(side_effect=_export)
        SERVER.state.active_boxes_by_id["box-export"] = handle

        response = await SERVER.export_box("demo", "box-export", req=None, _auth={})

        self.assertEqual(response.status_code, 200)
        self.assertEqual(response.body, b"archive-bytes")
        handle.export.assert_awaited_once_with(dest=ANY, options=ANY)

    async def test_import_box_caches_imported_handle(self) -> None:
        imported = _make_box_handle("box-imported")
        runtime = SimpleNamespace(import_box=AsyncMock(return_value=imported))
        SERVER.state.runtime = runtime
        request = _DummyRequest(b"fake archive")

        response = await SERVER.import_box("demo", request, name=None, _auth={})

        payload = json.loads(response.body)
        self.assertEqual(response.status_code, 201)
        self.assertEqual(payload["box_id"], "box-imported")
        self.assertIn("box-imported", SERVER.state.active_boxes_by_id)
        runtime.import_box.assert_awaited_once_with(
            ANY, name=None, untrusted=True
        )

    async def test_stop_box_evicts_cached_handle_by_canonical_id(self) -> None:
        handle = _make_box_handle("box-stop")
        SERVER.state.active_boxes_by_id["box-stop"] = handle
        runtime = SimpleNamespace(get=AsyncMock(return_value=handle))
        SERVER.state.runtime = runtime

        response = await SERVER.stop_box("demo", "box-stop", req=None, _auth={})

        self.assertEqual(response["box_id"], "box-stop")
        self.assertNotIn("box-stop", SERVER.state.active_boxes_by_id)
        runtime.get.assert_not_called()

    async def test_remove_box_evicts_cached_handle_using_canonical_id(self) -> None:
        cached = _make_box_handle("box-canonical", name="friendly-name")
        SERVER.state.active_boxes_by_id["box-canonical"] = cached
        runtime = SimpleNamespace(
            list_info=AsyncMock(return_value=[await cached.info()]),
            remove=AsyncMock(return_value=None),
        )
        SERVER.state.runtime = runtime

        response = await SERVER.remove_box(
            "demo", "friendly-name", force=False, _auth={}
        )

        self.assertEqual(response.status_code, 204)
        runtime.list_info.assert_awaited_once_with()
        runtime.remove.assert_awaited_once_with("friendly-name", force=False)
        self.assertNotIn("box-canonical", SERVER.state.active_boxes_by_id)

    async def test_head_uses_snapshot_lookup_without_attaching_handle(self) -> None:
        info = _make_box_info("box-head")
        runtime = SimpleNamespace(list_info=AsyncMock(return_value=[info]))
        SERVER.state.runtime = runtime

        response = await SERVER.box_exists("demo", "box-head", _auth={})

        self.assertEqual(response.status_code, 204)
        runtime.list_info.assert_awaited_once_with()


def _tar_of(entries: dict[str, bytes | None]) -> bytes:
    """An archive holding `entries`: bytes for a file, None for a directory."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tar:
        for name, data in entries.items():
            info = tarfile.TarInfo(name)
            if data is None:
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                tar.addfile(info)
            else:
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


class UploadSourceTests(unittest.IsolatedAsyncioTestCase):
    """What `upload_files` hands `copy_in` after extracting an upload.

    Into an existing destination the SDK copies a directory under its own
    name unless the source ends in `/.`, so the server must not hand it the
    extraction directory itself.
    """

    async def asyncSetUp(self) -> None:
        SERVER.state.active_boxes_by_id = {}
        SERVER.state.active_boxes_lock = asyncio.Lock()

    async def _copied_source(self, archive: bytes) -> tuple[str, bool]:
        seen: dict[str, object] = {}

        async def copy_in(source, path, options):
            seen["source"] = source
            seen["is_file"] = os.path.isfile(source)

        handle = _make_box_handle("box-upload")
        handle.copy_in = AsyncMock(side_effect=copy_in)
        SERVER.state.active_boxes_by_id["box-upload"] = handle

        response = await SERVER.upload_files(
            "demo",
            "box-upload",
            path="/root/dst",
            overwrite=True,
            request=_DummyRequest(archive),
            _auth={},
        )

        self.assertEqual(response.status_code, 204)
        return seen["source"], seen["is_file"]

    async def test_a_lone_file_is_copied_by_itself(self) -> None:
        # It must land *as* `path`, as it did when the server copied the
        # extraction directory's contents with include_parent=False.
        source, is_file = await self._copied_source(_tar_of({"notes.txt": b"hi"}))

        self.assertTrue(source.endswith(os.sep + "notes.txt"), source)
        self.assertTrue(is_file)

    async def test_anything_else_is_copied_as_the_extracted_contents(self) -> None:
        source, _ = await self._copied_source(
            _tar_of({"proj/": None, "proj/a.txt": b"a"})
        )

        self.assertTrue(source.endswith(os.sep + "extracted/."), source)


class _FakeExecution:
    def __init__(self, execution_id: str) -> None:
        self._id = execution_id
        self._done = asyncio.Event()
        self.killed = False
        self.resized: tuple[int, int] | None = None

    def id(self) -> str:
        return self._id

    async def wait(self):
        await self._done.wait()
        return SimpleNamespace(exit_code=None, error_message=None)

    async def kill(self) -> None:
        self.killed = True

    async def resize_tty(self, rows: int, cols: int) -> None:
        self.resized = (rows, cols)

    def finish(self) -> None:
        self._done.set()


def _make_execution_info(
    execution_id: str,
    *,
    started_at: int = 1_700_000_000_000,
    main: bool = False,
):
    return SimpleNamespace(
        execution_id=execution_id,
        argv=["sleep", "300"],
        started_at=started_at,
        tty=False,
        is_main_session=main,
    )


class ExecutionRecoveryTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        SERVER.state.runtime = None
        SERVER.state.active_executions = {}
        SERVER.state.active_boxes_by_id = {}
        SERVER.state.active_boxes_lock = asyncio.Lock()
        self.executions: list[_FakeExecution] = []

    async def asyncTearDown(self) -> None:
        for execution in self.executions:
            execution.finish()
        await asyncio.sleep(0)

    def _box(self, box_id: str = "box-1"):
        handle = _make_box_handle(box_id)
        SERVER.state.active_boxes_by_id[box_id] = handle
        # `box.executions()` is synchronous on every SDK; only its methods await.
        handle.executions = MagicMock(
            return_value=SimpleNamespace(
                list=AsyncMock(return_value=[]),
                get=AsyncMock(),
            )
        )
        return handle

    @staticmethod
    def _sessions(handle):
        """The fake execution namespace behind one box handle."""
        return handle.executions.return_value

    def _fake(self, exec_id: str) -> _FakeExecution:
        execution = _FakeExecution(exec_id)
        self.executions.append(execution)
        return execution

    async def test_get_execution_recovers_a_main_session_from_the_guest(self) -> None:
        handle = self._box()
        info = _make_execution_info("container-1", main=True)
        execution = self._fake("container-1")
        self._sessions(handle).list.return_value = [info]
        self._sessions(handle).get.return_value = execution

        body = await SERVER.get_execution(
            "demo", "box-1", "container-1", _auth={}
        )

        self.assertEqual(body["execution_id"], "container-1")
        self.assertEqual(body["status"], "running")
        self.assertEqual(
            body["started_at"],
            datetime.fromtimestamp(
                info.started_at / 1000, tz=timezone.utc
            ).isoformat(),
        )
        active = SERVER.state.active_executions["container-1"]
        self.assertIs(active.the_execution, execution)
        self.assertIsNone(active.stdout)
        self._sessions(handle).get.assert_awaited_once_with("container-1")

    async def test_get_execution_404s_when_the_guest_also_has_no_session(self) -> None:
        handle = self._box()

        with self.assertRaises(SERVER.HTTPException) as ctx:
            await SERVER.get_execution("demo", "box-1", "missing", _auth={})

        self.assertEqual(ctx.exception.status_code, 404)
        self._sessions(handle).get.assert_not_awaited()

    async def test_execution_from_another_box_is_not_recovered(self) -> None:
        self._box("box-2")
        execution = self._fake("exec-1")
        SERVER.state.active_executions["exec-1"] = SERVER.ActiveExecution(
            the_execution=execution,
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=None,
        )

        with self.assertRaises(SERVER.HTTPException) as ctx:
            await SERVER.get_execution("demo", "box-2", "exec-1", _auth={})

        self.assertEqual(ctx.exception.status_code, 404)

    async def test_signal_recovers_a_guest_session_and_uses_its_control_handle(
        self,
    ) -> None:
        handle = self._box()
        info = _make_execution_info("exec-1")
        execution = self._fake("exec-1")
        self._sessions(handle).list.return_value = [info]
        self._sessions(handle).get.return_value = execution

        response = await SERVER.signal_execution(
            "demo",
            "box-1",
            "exec-1",
            SERVER.SignalRequest(signal=15),
            _auth={},
        )

        self.assertEqual(response.status_code, 204)
        self.assertTrue(execution.killed)


class WebSocketAttachTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        SERVER.state.runtime = SimpleNamespace(get=AsyncMock(return_value=None))
        SERVER.state.server_config = None
        SERVER.state.active_executions = {}
        SERVER.state.active_boxes_by_id = {}
        SERVER.state.active_boxes_lock = asyncio.Lock()

    async def _run_ws(
        self,
        path: str,
        incoming: list[dict],
        *,
        headers: list[tuple[bytes, bytes]] | None = None,
        query_string: bytes = b"",
    ) -> list[dict]:
        sent: list[dict] = []
        queue: asyncio.Queue[dict] = asyncio.Queue()
        await queue.put({"type": "websocket.connect"})
        for msg in incoming:
            await queue.put(msg)

        async def receive():
            return await queue.get()

        async def send(msg):
            sent.append(msg)

        scope = {
            "type": "websocket",
            "asgi": {"version": "3.0"},
            "http_version": "1.1",
            "scheme": "ws",
            "path": path,
            "raw_path": path.encode(),
            "query_string": query_string,
            "headers": (
                headers
                if headers is not None
                else [(b"authorization", b"Bearer test-token")]
            ),
            "extensions": {"websocket.http.response": {}},
        }
        await SERVER.app(scope, receive, send)
        return sent

    async def test_attach_streams_stdout_stderr_and_exit_even_after_fast_exit(self) -> None:
        async def _chunks(items):
            for item in items:
                yield item

        execution = SimpleNamespace(
            id=lambda: "exec-fast",
            stdout=lambda: _chunks(["hello\n"]),
            stderr=lambda: _chunks([b"warn\n"]),
            stdin=lambda: SimpleNamespace(send_input=AsyncMock(), close=AsyncMock()),
            wait=AsyncMock(return_value=SimpleNamespace(exit_code=0, error_message=None)),
        )
        active = SERVER.ActiveExecution(
            the_execution=execution,
            box_id="box-1",
            stdout=execution.stdout(),
            stderr=execution.stderr(),
            stdin=execution.stdin(),
            output_queue=asyncio.Queue(),
        )
        SERVER.state.active_executions["exec-fast"] = active
        await SERVER.watch_execution(active)

        sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-fast/attach",
            incoming=[],
        )

        self.assertEqual(sent[0]["type"], "websocket.accept")
        binary_frames = [m["bytes"] for m in sent if m["type"] == "websocket.send" and "bytes" in m]
        self.assertIn(b"\x01hello\n", binary_frames)
        self.assertIn(b"\x02warn\n", binary_frames)
        text_frames = [json.loads(m["text"]) for m in sent if m["type"] == "websocket.send" and "text" in m]
        self.assertEqual(text_frames, [{"type": "exit", "exit_code": 0}])
        self.assertEqual(sent[-1], {"type": "websocket.close", "code": 1000, "reason": ""})

    async def test_attach_recovers_output_for_finished_execution(self) -> None:
        async def _control_stdout():
            if False:
                yield b""

        async def _retained_stdout():
            yield "retained\n"

        async def _empty_stderr():
            if False:
                yield b""

        control_execution = SimpleNamespace(
            stdout=lambda: _control_stdout(),
            stderr=lambda: _empty_stderr(),
            wait=AsyncMock(return_value=SimpleNamespace(exit_code=0, error_message=None)),
        )
        attached_execution = SimpleNamespace(
            stdout=_retained_stdout,
            stderr=_empty_stderr,
            stdin=lambda: SimpleNamespace(send_input=AsyncMock(), close=AsyncMock()),
            wait=AsyncMock(return_value=SimpleNamespace(exit_code=0, error_message=None)),
        )
        handle = _make_box_handle("box-1")
        handle.executions = MagicMock(
            return_value=SimpleNamespace(attach=AsyncMock(return_value=attached_execution))
        )
        SERVER.state.active_boxes_by_id["box-1"] = handle
        active = SERVER.ActiveExecution(
            the_execution=control_execution,
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=None,
            output_queue=None,
        )
        SERVER.state.active_executions["exec-finished-recovered"] = active
        await SERVER.watch_execution(active)

        sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-finished-recovered/attach",
            incoming=[],
        )

        handle.executions.return_value.attach.assert_awaited_once_with(
            "exec-finished-recovered", stdin=True
        )
        binary_frames = [m["bytes"] for m in sent if m["type"] == "websocket.send" and "bytes" in m]
        self.assertEqual(binary_frames, [b"\x01retained\n"])
        text_frames = [json.loads(m["text"]) for m in sent if m["type"] == "websocket.send" and "text" in m]
        self.assertEqual(text_frames, [{"type": "exit", "exit_code": 0}])

    async def test_attach_forwards_stdin_and_control_frames(self) -> None:
        done = asyncio.Event()
        stdin = SimpleNamespace(send_input=AsyncMock(), close=AsyncMock())
        execution = SimpleNamespace(
            resize_tty=AsyncMock(),
            signal=AsyncMock(),
            wait=AsyncMock(side_effect=lambda: done.wait()),
        )
        active = SERVER.ActiveExecution(
            the_execution=execution,
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=stdin,
            output_queue=asyncio.Queue(),
        )
        SERVER.state.active_executions["exec-live"] = active

        sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-live/attach",
            incoming=[
                {"type": "websocket.receive", "bytes": b"ping\n"},
                {"type": "websocket.receive", "text": json.dumps({"type": "resize", "rows": 40, "cols": 120})},
                {"type": "websocket.receive", "text": json.dumps({"type": "signal", "sig": 15})},
                {"type": "websocket.receive", "text": json.dumps({"type": "signal", "sig": 9})},
                {"type": "websocket.receive", "text": json.dumps({"type": "stdin_eof"})},
                {"type": "websocket.disconnect", "code": 1000},
            ],
        )

        stdin.send_input.assert_awaited_once_with(b"ping\n")
        execution.resize_tty.assert_awaited_once_with(40, 120)
        execution.signal.assert_awaited_once_with(15)
        stdin.close.assert_awaited_once()
        text_frames = [json.loads(m["text"]) for m in sent if m["type"] == "websocket.send" and "text" in m]
        self.assertEqual(len(text_frames), 1)
        self.assertEqual(text_frames[0]["type"], "error")
        self.assertIn("signal 9 not allowed", text_frames[0]["message"])
        self.assertFalse(active.attached)

    async def test_attach_read_only_refuses_writes_and_closes_on_stdin(self) -> None:
        stdin = SimpleNamespace(send_input=AsyncMock(), close=AsyncMock())
        active = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(resize_tty=AsyncMock(), signal=AsyncMock()),
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=stdin,
            output_queue=asyncio.Queue(),
        )
        SERVER.state.active_executions["exec-ro"] = active

        sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-ro/attach",
            query_string=b"stdin=0",
            incoming=[
                {"type": "websocket.receive", "text": json.dumps({"type": "resize", "rows": 24, "cols": 80})},
                {"type": "websocket.receive", "bytes": b"nope"},
            ],
        )

        stdin.send_input.assert_not_awaited()
        text_frames = [json.loads(m["text"]) for m in sent if m["type"] == "websocket.send" and "text" in m]
        self.assertEqual([f["code"] for f in text_frames], ["read_only_attach", "read_only_attach"])
        self.assertEqual(sent[-1]["type"], "websocket.close")
        self.assertEqual(sent[-1]["code"], 1008)

    async def test_read_only_attach_keeps_stdin_for_later_writable_attach(self) -> None:
        release = asyncio.Event()
        stream_release = asyncio.Event()

        async def _block():
            await release.wait()
            return SimpleNamespace(exit_code=0, error_message=None)

        stdin = SimpleNamespace(send_input=AsyncMock(), close=AsyncMock())

        async def _stdout():
            yield "early\n"
            await stream_release.wait()
            yield "late\n"

        def _missing_stderr():
            raise RuntimeError("stderr stream not available")

        attached_exec = SimpleNamespace(
            stdout=_stdout,
            stderr=_missing_stderr,
            stdin=lambda: stdin,
            wait=AsyncMock(side_effect=_block),
        )
        handle = _make_box_handle("box-1")
        handle.executions = MagicMock(
            return_value=SimpleNamespace(attach=AsyncMock(return_value=attached_exec))
        )
        SERVER.state.active_boxes_by_id["box-1"] = handle
        SERVER.state.active_executions["exec-ro-first"] = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(),
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=None,
            output_queue=None,
        )

        await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-ro-first/attach",
            query_string=b"stdin=0",
            incoming=[{"type": "websocket.disconnect", "code": 1000}],
        )
        stdin.send_input.assert_not_awaited()
        # Stdin is claimed with the single output reader, whatever this session allows.
        handle.executions.return_value.attach.assert_awaited_once_with("exec-ro-first", stdin=True)

        stream_release.set()
        await asyncio.sleep(0.01)

        sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-ro-first/attach",
            incoming=[
                {"type": "websocket.receive", "bytes": b"ping\n"},
                {"type": "websocket.disconnect", "code": 1000},
            ],
        )
        stdin.send_input.assert_awaited_once_with(b"ping\n")
        # No second SDK attach: the same output queue keeps streaming across sessions.
        handle.executions.return_value.attach.assert_awaited_once_with("exec-ro-first", stdin=True)
        binary_frames = [m["bytes"] for m in sent if m["type"] == "websocket.send" and "bytes" in m]
        self.assertEqual(binary_frames, [b"\x01late\n"])

    async def _leased_execution(self, exec_id: str) -> tuple[MagicMock, SERVER.ActiveExecution, asyncio.Event]:
        """Model the guest's single reader lease: a second attach while the first
        output stream is open fails with AlreadyExists."""
        release = asyncio.Event()
        stream_release = asyncio.Event()
        stdin = SimpleNamespace(send_input=AsyncMock(), close=AsyncMock())
        stream_open = False

        async def _stdout():
            nonlocal stream_open
            stream_open = True
            yield "queued\n"
            await stream_release.wait()
            yield "after\n"
            stream_open = False

        async def _empty():
            if False:
                yield b""

        async def _block():
            await release.wait()
            return SimpleNamespace(exit_code=0, error_message=None)

        async def _attach(requested_id, *, stdin=True):
            if stream_open:
                raise RuntimeError("already exists: execution has an active reader")
            return SimpleNamespace(
                stdout=_stdout,
                stderr=_empty,
                stdin=lambda: handle_stdin,
                wait=AsyncMock(side_effect=_block),
            )

        handle_stdin = stdin
        attach = AsyncMock(side_effect=_attach)
        handle = _make_box_handle("box-1")
        handle.executions = MagicMock(return_value=SimpleNamespace(attach=attach))
        SERVER.state.active_boxes_by_id["box-1"] = handle
        active = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(),
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=None,
            output_queue=None,
        )
        SERVER.state.active_executions[exec_id] = active
        self.addAsyncCleanup(self._finish_leased, active, release, stream_release)
        return attach, active, stream_release

    async def _finish_leased(self, active, release: asyncio.Event, stream_release: asyncio.Event) -> None:
        stream_release.set()
        release.set()
        if active.watcher_task is not None:
            try:
                await asyncio.wait_for(active.watcher_task, 1)
            except (asyncio.TimeoutError, asyncio.CancelledError):
                active.watcher_task.cancel()

    async def test_attach_after_stdin_eof_keeps_reader_and_refuses_stdin(self) -> None:
        attach, active, _ = await self._leased_execution("exec-eof")
        path = "/v1/default/boxes/box-1/executions/exec-eof/attach"

        first = await self._run_ws(
            path,
            incoming=[
                {"type": "websocket.receive", "text": json.dumps({"type": "stdin_eof"})},
                {"type": "websocket.disconnect", "code": 1000},
            ],
        )
        self.assertEqual(first[0]["type"], "websocket.accept")
        self.assertIsNone(active.stdin)
        watcher = active.watcher_task
        first_frames = [m["bytes"] for m in first if m["type"] == "websocket.send" and "bytes" in m]
        self.assertEqual(first_frames, [b"\x01queued\n"])

        second = await self._run_ws(
            path,
            incoming=[
                {"type": "websocket.receive", "bytes": b"late\n"},
                {"type": "websocket.disconnect", "code": 1000},
            ],
        )
        self.assertEqual(second[0]["type"], "websocket.accept")
        attach.assert_awaited_once_with("exec-eof", stdin=True)
        binary_frames = [m["bytes"] for m in second if m["type"] == "websocket.send" and "bytes" in m]
        # "queued" was delivered to the first session; the same watcher keeps the reader.
        self.assertEqual(binary_frames, [])
        self.assertIs(active.watcher_task, watcher)
        self.assertFalse(watcher.done())
        text_frames = [json.loads(m["text"]) for m in second if m["type"] == "websocket.send" and "text" in m]
        self.assertEqual(
            [(f["code"], f["message"]) for f in text_frames],
            [("stdin_unavailable", "stdin is not available on this execution")],
        )
        self.assertFalse(active.attached)

    async def test_attach_denials_auth_query_and_conflict(self) -> None:
        active = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(),
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=None,
            attached=True,
            output_queue=asyncio.Queue(),
        )
        SERVER.state.active_executions["exec-busy"] = active

        cases = [
            (401, [], b""),
            (400, [(b"authorization", b"Bearer tok")], b"stdin=maybe"),
            (409, [(b"authorization", b"Bearer tok")], b""),
        ]
        for expected_status, headers, query in cases:
            with self.subTest(expected_status=expected_status):
                sent = await self._run_ws(
                    "/v1/default/boxes/box-1/executions/exec-busy/attach",
                    incoming=[],
                    headers=headers,
                    query_string=query,
                )
                self.assertEqual(sent[0]["type"], "websocket.http.response.start")
                self.assertEqual(sent[0]["status"], expected_status)

    async def test_attach_recovered_execution_cancels_control_watcher_and_drains_output(self) -> None:
        control_done = asyncio.Event()

        async def _control_wait():
            await control_done.wait()
            return SimpleNamespace(exit_code=0, error_message=None)

        async def _slow_stdout():
            await asyncio.sleep(0.05)
            yield "recovered-output\n"

        def _missing_stderr():
            raise RuntimeError("stderr stream not available")

        attached_exec = SimpleNamespace(
            stdout=_slow_stdout,
            stderr=_missing_stderr,
            stdin=lambda: SimpleNamespace(send_input=AsyncMock(), close=AsyncMock()),
            wait=AsyncMock(return_value=SimpleNamespace(exit_code=0, error_message=None)),
        )
        handle = _make_box_handle("box-1")
        handle.executions = MagicMock(
            return_value=SimpleNamespace(
                list=AsyncMock(return_value=[_make_execution_info("exec-rec")]),
                get=AsyncMock(return_value=SimpleNamespace(wait=_control_wait)),
                attach=AsyncMock(return_value=attached_exec),
            )
        )
        SERVER.state.active_boxes_by_id["box-1"] = handle

        # First recover via HTTP status (starts control-only watcher).
        await SERVER.get_execution("default", "box-1", "exec-rec", _auth={})
        old_watcher = SERVER.state.active_executions["exec-rec"].watcher_task
        self.assertIsNotNone(old_watcher)

        # Trigger control handle completion right as attach runs; old watcher must be cancelled.
        control_done.set()
        sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-rec/attach",
            incoming=[],
        )

        self.assertTrue(old_watcher.cancelled() or old_watcher.done())
        self.assertEqual(sent[0]["type"], "websocket.accept")
        binary_frames = [m["bytes"] for m in sent if m["type"] == "websocket.send" and "bytes" in m]
        self.assertIn(b"\x01recovered-output\n", binary_frames)
        text_frames = [json.loads(m["text"]) for m in sent if m["type"] == "websocket.send" and "text" in m]
        self.assertEqual(text_frames, [{"type": "exit", "exit_code": 0}])

    async def test_attach_recovered_execution_prevents_concurrent_toctou_race(self) -> None:
        attach_entered = asyncio.Event()
        release_attach = asyncio.Event()

        async def _blocking_attach(exec_id, stdin=True):
            attach_entered.set()
            await release_attach.wait()
            async def _empty():
                if False:
                    yield b""
            return SimpleNamespace(
                stdout=_empty,
                stderr=_empty,
                stdin=lambda: None,
                wait=AsyncMock(return_value=SimpleNamespace(exit_code=0, error_message=None)),
            )

        handle = _make_box_handle("box-1")
        handle.executions = MagicMock(
            return_value=SimpleNamespace(attach=AsyncMock(side_effect=_blocking_attach))
        )
        SERVER.state.active_boxes_by_id["box-1"] = handle
        SERVER.state.active_executions["exec-race"] = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(),
            box_id="box-1",
            stdout=None,
            stderr=None,
            stdin=None,
            output_queue=None,
        )

        first = asyncio.create_task(
            self._run_ws(
                "/v1/default/boxes/box-1/executions/exec-race/attach",
                incoming=[{"type": "websocket.disconnect", "code": 1000}],
            )
        )
        await attach_entered.wait()

        second_sent = await self._run_ws(
            "/v1/default/boxes/box-1/executions/exec-race/attach",
            incoming=[],
        )
        self.assertEqual(second_sent[0]["type"], "websocket.http.response.start")
        self.assertEqual(second_sent[0]["status"], 409)

        release_attach.set()
        await first
        self.assertFalse(SERVER.state.active_executions["exec-race"].attached)

    async def test_attach_sanitizes_runtime_and_control_exceptions(self) -> None:
        secret = "secret-internal-path:/var/lib/boxlite/private.db"
        handle = _make_box_handle("box-err")
        handle.executions = MagicMock(
            return_value=SimpleNamespace(
                list=AsyncMock(side_effect=RuntimeError(f"invalid state: {secret}")),
                attach=AsyncMock(side_effect=RuntimeError(f"internal error: {secret}")),
            )
        )
        SERVER.state.active_boxes_by_id["box-err"] = handle

        # Lookup RuntimeError must return classified status/code without raw exception text.
        sent = await self._run_ws(
            "/v1/default/boxes/box-err/executions/exec-1/attach",
            incoming=[],
        )
        self.assertEqual(sent[0]["type"], "websocket.http.response.start")
        self.assertEqual(sent[0]["status"], 409)
        body = json.loads(
            b"".join(m.get("body", b"") for m in sent if m["type"] == "websocket.http.response.body")
        )
        self.assertEqual(body["error"]["code"], "invalid_state")
        self.assertNotIn(secret, body["error"]["message"])

        # Attach RuntimeError must also sanitize the denial body.
        SERVER.state.active_executions["exec-2"] = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(),
            box_id="box-err",
            stdout=None,
            stderr=None,
            stdin=None,
            output_queue=None,
        )
        sent = await self._run_ws(
            "/v1/default/boxes/box-err/executions/exec-2/attach",
            incoming=[],
        )
        self.assertEqual(sent[0]["status"], 500)
        body = json.loads(
            b"".join(m.get("body", b"") for m in sent if m["type"] == "websocket.http.response.body")
        )
        self.assertEqual(body["error"]["code"], "internal")
        self.assertNotIn(secret, body["error"]["message"])

        # In-session stdin/control exceptions must not leak raw exception details.
        done = asyncio.Event()
        SERVER.state.active_executions["exec-3"] = SERVER.ActiveExecution(
            the_execution=SimpleNamespace(
                resize_tty=AsyncMock(side_effect=RuntimeError(secret)),
                signal=AsyncMock(side_effect=RuntimeError(secret)),
                wait=AsyncMock(side_effect=lambda: done.wait()),
            ),
            box_id="box-err",
            stdout=None,
            stderr=None,
            stdin=SimpleNamespace(
                send_input=AsyncMock(side_effect=RuntimeError(secret)),
                close=AsyncMock(),
            ),
            output_queue=asyncio.Queue(),
        )
        sent = await self._run_ws(
            "/v1/default/boxes/box-err/executions/exec-3/attach",
            incoming=[
                {"type": "websocket.receive", "bytes": b"hi"},
                {"type": "websocket.receive", "text": "{bad-json"},
                {"type": "websocket.receive", "text": json.dumps({"type": "resize", "rows": 24, "cols": 80})},
                {"type": "websocket.receive", "text": json.dumps({"type": "signal", "sig": 15})},
                {"type": "websocket.disconnect", "code": 1000},
            ],
        )
        text_frames = [
            json.loads(m["text"]) for m in sent if m["type"] == "websocket.send" and "text" in m
        ]
        self.assertEqual(
            [f["message"] for f in text_frames],
            ["stdin write failed", "invalid control frame", "resize failed", "signal 15 failed"],
        )
        for frame in text_frames:
            self.assertNotIn(secret, frame["message"])


class NetworkRateLimitMappingTests(unittest.TestCase):
    def test_build_box_options_passes_positive_caps_only(self):
        req = SERVER.CreateBoxRequest(
            image="alpine:latest",
            advanced=SERVER.CreateBoxAdvancedOptions(
                network_rate_limit=SERVER.NetworkRateLimit(tx_kbps=10_000, rx_kbps=0)
            ),
        )
        advanced = SERVER.build_box_options(req).kwargs["advanced"]
        self.assertEqual(advanced.kwargs["network_rate_limit"].kwargs, {"tx_kbps": 10_000})

    def test_zero_caps_are_left_to_the_runtime_default(self):
        req = SERVER.CreateBoxRequest(
            image="alpine:latest",
            advanced=SERVER.CreateBoxAdvancedOptions(
                network_rate_limit=SERVER.NetworkRateLimit(tx_kbps=0, rx_kbps=None)
            ),
        )
        advanced = SERVER.build_box_options(req).kwargs["advanced"]
        self.assertEqual(advanced.kwargs["network_rate_limit"].kwargs, {})

    def test_caps_require_a_network(self):
        req = SERVER.CreateBoxRequest(
            image="alpine:latest",
            network=SERVER.NetworkSpec(mode="disabled", allow_net=[]),
            advanced=SERVER.CreateBoxAdvancedOptions(
                network_rate_limit=SERVER.NetworkRateLimit(tx_kbps=10_000)
            ),
        )
        with patch.object(SERVER.boxlite, "NetworkSpec", create=True):
            with self.assertRaises(ValueError):
                SERVER.build_box_options(req)

    def test_platform_only_fields_are_refused_under_both_spellings(self):
        import pydantic

        for field in (
            "tx_burst_bytes",
            "rx_burst_bytes",
            "tx_pps",
            "rx_pps",
            "max_active_connections",
            "max_new_cps",
            "cps_burst",
            "txBurstBytes",
            "rxBurstBytes",
            "txPps",
            "rxPps",
            "maxActiveConnections",
            "maxNewCps",
            "cpsBurst",
        ):
            for value in (0, 5242880):
                with self.subTest(field=field, value=value):
                    with self.assertRaises(pydantic.ValidationError):
                        SERVER.CreateBoxRequest(
                            image="alpine:latest",
                            advanced=SERVER.CreateBoxAdvancedOptions(
                                network_rate_limit={"tx_kbps": 1000, field: value}
                            ),
                        )


if __name__ == "__main__":
    unittest.main()
