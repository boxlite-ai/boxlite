"""Unit tests for streaming copy_in_stream / copy_out_stream APIs."""

from __future__ import annotations

import asyncio
import gc
import sys
import types
from dataclasses import dataclass

import pytest

import boxlite
from boxlite.simplebox import SimpleBox


def _sync_api():
    pytest.importorskip("greenlet")
    from boxlite.sync_api import SyncBoxlite, SyncSimpleBox

    return SyncBoxlite, SyncSimpleBox


@dataclass
class FakeCopyOptions:
    recursive: bool = False
    overwrite: bool = True
    follow_symlinks: bool = False


class FakeBoxOptions:
    def __init__(self, **kwargs) -> None:
        self.kwargs = kwargs


class FakeCopyInWriter:
    def __init__(
        self,
        *,
        write_error: Exception | None = None,
        close_started: asyncio.Event | None = None,
        close_gate: asyncio.Event | None = None,
    ) -> None:
        self.chunks: list[bytes] = []
        self.closed = False
        self.aborted = False
        self._write_error = write_error
        self._close_started = close_started
        self._close_gate = close_gate

    async def write(self, chunk: bytes) -> None:
        await asyncio.sleep(0)
        if self._write_error is not None:
            raise self._write_error
        self.chunks.append(bytes(chunk))

    async def close(self) -> None:
        await asyncio.sleep(0)
        if self._close_started is not None:
            self._close_started.set()
        if self._close_gate is not None:
            await self._close_gate.wait()
        self.closed = True

    async def abort(self) -> None:
        await asyncio.sleep(0)
        self.aborted = True


class FakeCopyOutStream:
    def __init__(
        self, chunks: list[bytes], *, read_error: Exception | None = None
    ) -> None:
        self._chunks = list(chunks)
        self._idx = 0
        self._read_error = read_error
        self.closed = False

    def __aiter__(self) -> FakeCopyOutStream:
        return self

    async def __anext__(self) -> bytes:
        await asyncio.sleep(0)
        if self._idx >= len(self._chunks):
            if self._read_error is not None:
                err = self._read_error
                self._read_error = None
                raise err
            raise StopAsyncIteration
        chunk = self._chunks[self._idx]
        self._idx += 1
        return chunk

    async def close(self) -> None:
        await asyncio.sleep(0)
        self.closed = True


class FakePyBox:
    def __init__(
        self,
        *,
        writer: FakeCopyInWriter | None = None,
        out_chunks: list[bytes] | None = None,
    ) -> None:
        self.id = "fake-box-id"
        self.name = "fake-box"
        self.writer = writer or FakeCopyInWriter()
        self.out_stream = FakeCopyOutStream(out_chunks or [])
        self.open_copy_in_calls: list[tuple[str, FakeCopyOptions | None]] = []
        self.copy_out_stream_calls: list[tuple[str, FakeCopyOptions | None]] = []

    async def __aenter__(self):
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        return None

    async def stop(self) -> None:
        return None

    async def open_copy_in(
        self, container_dest: str, options: FakeCopyOptions | None = None
    ) -> FakeCopyInWriter:
        await asyncio.sleep(0)
        self.open_copy_in_calls.append((container_dest, options))
        return self.writer

    async def copy_out_stream(
        self, container_src: str, options: FakeCopyOptions | None = None
    ) -> FakeCopyOutStream:
        await asyncio.sleep(0)
        self.copy_out_stream_calls.append((container_src, options))
        return self.out_stream


class FakeBoxlite:
    def __init__(self, py_box: FakePyBox | None = None) -> None:
        self.py_box = py_box or FakePyBox()

    @classmethod
    def default(cls) -> FakeBoxlite:
        return cls()

    async def create(self, options, name=None) -> FakePyBox:
        await asyncio.sleep(0)
        return self.py_box


@pytest.fixture
def fake_native(monkeypatch):
    py_box = FakePyBox()
    runtime = FakeBoxlite(py_box)
    native = types.ModuleType("boxlite.boxlite")
    native.Boxlite = type(
        "Boxlite",
        (),
        {"default": classmethod(lambda cls: runtime)},
    )
    native.BoxOptions = FakeBoxOptions
    native.CopyOptions = FakeCopyOptions
    monkeypatch.setitem(sys.modules, "boxlite.boxlite", native)
    return py_box, runtime


class TestAsyncSimpleBoxCopyStream:
    @pytest.mark.asyncio
    async def test_copy_in_stream_async_and_sync_iterables(self, fake_native):
        py_box, _ = fake_native

        async def async_chunks():
            yield b"hello-"
            yield b"world"

        async with SimpleBox(image="alpine:latest") as box:
            await box.copy_in_stream(async_chunks(), "/app/dest", overwrite=False)

        assert py_box.writer.chunks == [b"hello-", b"world"]
        assert py_box.writer.closed is True
        assert py_box.writer.aborted is False
        dest, opts = py_box.open_copy_in_calls[0]
        assert dest == "/app/dest"
        assert opts == FakeCopyOptions(recursive=True, overwrite=False)

        py_box2 = FakePyBox()
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box2)
        ) as box:
            await box.copy_in_stream([b"a", b"b"], "/app/sync-dest")

        assert py_box2.writer.chunks == [b"a", b"b"]
        assert py_box2.writer.closed is True
        assert py_box2.writer.aborted is False
        _, opts2 = py_box2.open_copy_in_calls[0]
        assert opts2 == FakeCopyOptions(recursive=True, overwrite=True)

    @pytest.mark.asyncio
    async def test_copy_out_stream_normal_and_early_close(self, fake_native):
        py_box = FakePyBox(out_chunks=[b"chunk1", b"chunk2", b"chunk3"])
        async with SimpleBox(image="alpine:latest", runtime=FakeBoxlite(py_box)) as box:
            collected = []
            async for chunk in box.copy_out_stream("/app/src", follow_symlinks=True):
                collected.append(chunk)

        assert collected == [b"chunk1", b"chunk2", b"chunk3"]
        assert py_box.out_stream.closed is True
        src, opts = py_box.copy_out_stream_calls[0]
        assert src == "/app/src"
        assert opts == FakeCopyOptions(
            recursive=True, overwrite=True, follow_symlinks=True
        )

        # Early break / aclose must still close the underlying stream.
        py_box2 = FakePyBox(out_chunks=[b"first", b"second", b"third"])
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box2)
        ) as box:
            stream = box.copy_out_stream("/app/early")
            first = await stream.__anext__()
            assert first == b"first"
            await stream.aclose()

        assert py_box2.out_stream.closed is True

    @pytest.mark.asyncio
    async def test_copy_in_stream_aborts_on_source_exceptions(self, fake_native):
        async def failing_async():
            yield b"part1"
            raise ValueError("async boom")

        py_box1 = FakePyBox()
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box1)
        ) as box:
            with pytest.raises(ValueError, match="async boom"):
                await box.copy_in_stream(failing_async(), "/app/dest")

        assert py_box1.writer.chunks == [b"part1"]
        assert py_box1.writer.aborted is True
        assert py_box1.writer.closed is False

        def failing_sync():
            yield b"part1"
            raise RuntimeError("sync boom")

        py_box2 = FakePyBox()
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box2)
        ) as box:
            with pytest.raises(RuntimeError, match="sync boom"):
                await box.copy_in_stream(failing_sync(), "/app/dest")

        assert py_box2.writer.chunks == [b"part1"]
        assert py_box2.writer.aborted is True
        assert py_box2.writer.closed is False

    @pytest.mark.asyncio
    async def test_copy_in_stream_aborts_on_cancelled_error(self, fake_native):
        async def cancelling_async():
            yield b"part1"
            raise asyncio.CancelledError

        py_box = FakePyBox()
        async with SimpleBox(image="alpine:latest", runtime=FakeBoxlite(py_box)) as box:
            with pytest.raises(asyncio.CancelledError):
                await box.copy_in_stream(cancelling_async(), "/app/dest")

        assert py_box.writer.aborted is True
        assert py_box.writer.closed is False

    @pytest.mark.asyncio
    async def test_copy_in_stream_aborts_when_cancelled_during_close(self, fake_native):
        close_started = asyncio.Event()
        close_gate = asyncio.Event()
        writer = FakeCopyInWriter(close_started=close_started, close_gate=close_gate)
        py_box = FakePyBox(writer=writer)
        async with SimpleBox(image="alpine:latest", runtime=FakeBoxlite(py_box)) as box:
            task = asyncio.create_task(box.copy_in_stream([b"payload"], "/app/dest"))
            await close_started.wait()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

        assert writer.chunks == [b"payload"]
        assert writer.aborted is True
        assert writer.closed is False

    @pytest.mark.asyncio
    async def test_copy_in_stream_aborts_on_writer_error(self, fake_native):
        writer = FakeCopyInWriter(write_error=OSError("upload failed"))
        py_box = FakePyBox(writer=writer)
        async with SimpleBox(image="alpine:latest", runtime=FakeBoxlite(py_box)) as box:
            with pytest.raises(OSError, match="upload failed"):
                await box.copy_in_stream([b"payload"], "/app/dest")

        assert writer.aborted is True
        assert writer.closed is False

    @pytest.mark.asyncio
    async def test_empty_and_boundary_chunks(self, fake_native):
        # Empty sync & async streams
        py_box1 = FakePyBox()
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box1)
        ) as box:
            await box.copy_in_stream([], "/app/empty-sync")
        assert py_box1.writer.chunks == []
        assert py_box1.writer.closed is True

        async def empty_async():
            if False:
                yield b""

        py_box2 = FakePyBox()
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box2)
        ) as box:
            await box.copy_in_stream(empty_async(), "/app/empty-async")
        assert py_box2.writer.chunks == []
        assert py_box2.writer.closed is True

        # Empty copy_out_stream
        py_box_out = FakePyBox(out_chunks=[])
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box_out)
        ) as box:
            out = [c async for c in box.copy_out_stream("/app/empty")]
        assert out == []
        assert py_box_out.out_stream.closed is True

        # Mixed empty chunks, 1-byte, 256 KiB, bytearray, memoryview
        large = b"x" * (256 * 1024)
        chunks = [b"", b"a", b"", bytearray(b"bc"), memoryview(large), b""]
        py_box3 = FakePyBox()
        async with SimpleBox(
            image="alpine:latest", runtime=FakeBoxlite(py_box3)
        ) as box:
            await box.copy_in_stream(chunks, "/app/boundary")
        assert py_box3.writer.chunks == [b"a", b"bc", large]
        assert py_box3.writer.closed is True

    @pytest.mark.asyncio
    @pytest.mark.parametrize(
        "bad_input",
        [b"raw-bytes", bytearray(b"raw"), memoryview(b"raw"), "raw-str"],
    )
    async def test_copy_in_stream_rejects_single_buffer_or_str(
        self, fake_native, bad_input
    ):
        py_box, _ = fake_native
        async with SimpleBox(image="alpine:latest") as box:
            with pytest.raises(TypeError, match="not a single bytes/str object"):
                await box.copy_in_stream(bad_input, "/app/dest")  # type: ignore[arg-type]

        assert py_box.open_copy_in_calls == []

    @pytest.mark.asyncio
    async def test_unstarted_simplebox_raises_runtime_error(self, fake_native):
        box = SimpleBox(image="alpine:latest")
        with pytest.raises(RuntimeError, match="not started"):
            box.copy_out_stream("/app/src")
        with pytest.raises(RuntimeError, match="not started"):
            await box.copy_in_stream([b"data"], "/app/dest")


class TestSyncCopyStream:
    def test_sync_box_copy_in_stream_is_incremental(self, fake_native):
        SyncBoxlite, _ = _sync_api()
        py_box, _ = fake_native
        observed_before_second_yield: list[bytes] = []

        def incremental_gen():
            yield b"chunk-1"
            observed_before_second_yield.extend(py_box.writer.chunks)
            yield b"chunk-2"

        with SyncBoxlite.default() as runtime:
            sync_box = runtime.create(FakeBoxOptions(image="alpine:latest"))
            sync_box.copy_in_stream(
                incremental_gen(),
                "/app/inc",
                FakeCopyOptions(recursive=True, overwrite=False),
            )

        assert observed_before_second_yield == [b"chunk-1"]
        assert py_box.writer.chunks == [b"chunk-1", b"chunk-2"]
        assert py_box.writer.closed is True
        assert py_box.writer.aborted is False

    def test_sync_simplebox_copy_in_stream_success_empty_and_abort(self, fake_native):
        _, SyncSimpleBox = _sync_api()
        py_box, _ = fake_native

        with SyncSimpleBox(image="alpine:latest") as box:
            box.copy_in_stream(
                [b"", b"a", b"", b"b", b""], "/app/dest", overwrite=False
            )

        assert py_box.writer.chunks == [b"a", b"b"]
        assert py_box.writer.closed is True
        assert py_box.writer.aborted is False
        assert py_box.open_copy_in_calls[0][1] == FakeCopyOptions(
            recursive=True, overwrite=False
        )

        # Empty stream
        py_box.writer = FakeCopyInWriter()
        with SyncSimpleBox(image="alpine:latest") as box:
            box.copy_in_stream([], "/app/empty")
        assert py_box.writer.chunks == []
        assert py_box.writer.closed is True

        # Exception mid-stream aborts without closing
        py_box.writer = FakeCopyInWriter()

        def failing_gen():
            yield b"ok"
            raise ValueError("sync failure")

        with (
            SyncSimpleBox(image="alpine:latest") as box,
            pytest.raises(ValueError, match="sync failure"),
        ):
            box.copy_in_stream(failing_gen(), "/app/fail")

        assert py_box.writer.chunks == [b"ok"]
        assert py_box.writer.aborted is True
        assert py_box.writer.closed is False

    def test_sync_box_copy_in_stream_aborts_on_writer_error(self, fake_native):
        _, SyncSimpleBox = _sync_api()
        py_box, _ = fake_native
        py_box.writer = FakeCopyInWriter(write_error=OSError("disk full"))

        with (
            SyncSimpleBox(image="alpine:latest") as box,
            pytest.raises(OSError, match="disk full"),
        ):
            box.copy_in_stream([b"payload"], "/app/dest")

        assert py_box.writer.aborted is True
        assert py_box.writer.closed is False

    @pytest.mark.parametrize(
        "bad_input",
        [b"raw", bytearray(b"raw"), memoryview(b"raw"), "raw"],
    )
    def test_sync_copy_in_stream_rejects_single_buffer_or_str(
        self, fake_native, bad_input
    ):
        _, SyncSimpleBox = _sync_api()
        py_box, _ = fake_native
        with (
            SyncSimpleBox(image="alpine:latest") as box,
            pytest.raises(TypeError, match="not a single bytes/str object"),
        ):
            box.copy_in_stream(bad_input, "/app/dest")  # type: ignore[arg-type]
        assert py_box.open_copy_in_calls == []

    def test_sync_copy_out_stream_and_early_close(self, fake_native):
        _, SyncSimpleBox = _sync_api()
        py_box, _ = fake_native
        py_box.out_stream = FakeCopyOutStream([b"c1", b"c2", b"c3"])

        with SyncSimpleBox(image="alpine:latest") as box:
            chunks = list(box.copy_out_stream("/app/src", follow_symlinks=True))

        assert chunks == [b"c1", b"c2", b"c3"]
        assert py_box.out_stream.closed is True
        assert py_box.copy_out_stream_calls[0] == (
            "/app/src",
            FakeCopyOptions(recursive=True, overwrite=True, follow_symlinks=True),
        )

        # Closing generator early closes underlying stream
        py_box.out_stream = FakeCopyOutStream([b"c1", b"c2", b"c3"])
        with SyncSimpleBox(image="alpine:latest") as box:
            gen = box.copy_out_stream("/app/early")
            assert next(gen) == b"c1"
            gen.close()

        assert py_box.out_stream.closed is True

    def test_sync_copy_out_stream_closes_on_read_error(self, fake_native):
        _, SyncSimpleBox = _sync_api()
        py_box, _ = fake_native
        py_box.out_stream = FakeCopyOutStream(
            [b"c1"], read_error=OSError("stream broken")
        )
        with SyncSimpleBox(image="alpine:latest") as box:
            gen = box.copy_out_stream("/app/err")
            assert next(gen) == b"c1"
            with pytest.raises(OSError, match="stream broken"):
                next(gen)

        assert py_box.out_stream.closed is True

    def test_sync_copy_out_stream_close_and_gc_after_loop_shutdown(
        self, fake_native, monkeypatch
    ):
        _, SyncSimpleBox = _sync_api()
        py_box, _ = fake_native

        # Explicit gen.close() after SyncSimpleBox exit must not raise RuntimeError.
        py_box.out_stream = FakeCopyOutStream([b"c1", b"c2"])
        with SyncSimpleBox(image="alpine:latest") as box:
            gen = box.copy_out_stream("/app/after-exit")
            assert next(gen) == b"c1"
        gen.close()

        # GC finalization after SyncSimpleBox exit must not emit unraisable RuntimeError.
        unraisable: list[object] = []
        monkeypatch.setattr(sys, "unraisablehook", unraisable.append)
        py_box.out_stream = FakeCopyOutStream([b"c1", b"c2"])
        with SyncSimpleBox(image="alpine:latest") as box:
            gen2 = box.copy_out_stream("/app/after-exit-gc")
            assert next(gen2) == b"c1"
        del gen2
        gc.collect()
        assert unraisable == []

    def test_unstarted_sync_simplebox_raises_runtime_error(self, fake_native):
        _, SyncSimpleBox = _sync_api()
        box = SyncSimpleBox(image="alpine:latest")
        with pytest.raises(RuntimeError, match="not running"):
            box.copy_in_stream([b"x"], "/app/dest")
        with pytest.raises(RuntimeError, match="not running"):
            box.copy_out_stream("/app/src")


def test_native_streaming_exports_if_built():
    if not hasattr(boxlite, "CopyInWriter"):
        pytest.skip("native streaming bindings not built in this environment")
    assert hasattr(boxlite, "CopyOutStream")
    assert hasattr(boxlite.Box, "open_copy_in")
    assert hasattr(boxlite.Box, "copy_out_stream")
