"""Negative checks for the local Native coordinator without requiring KVM."""

import asyncio
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from acceptance import NativeWorker, RemoteWorker, Scene


class NativeWorkerTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.output = Path(tmp.name)
        self.worker = NativeWorker(Mock(returncode=1), Mock(), {})
        self.worker.home = self.output

    async def test_remote_target_rejected_before_spawn(self):
        with self.assertRaisesRegex(ValueError, "local Linux"):
            await NativeWorker.start("example.org", None, "tag", "worker", self.output)

    async def test_missing_staged_generation_fails_create(self):
        with (
            patch.object(RemoteWorker, "call", return_value={"box": "id"}),
            self.assertRaises(FileNotFoundError),
        ):
            await self.worker.call("create")

    async def test_recovery_never_converts_a_failed_close_to_success(self):
        scene = Scene(SimpleNamespace(output=self.output), "dind")
        scene.workers.append(self.worker)
        self.worker.spawn = AsyncMock(return_value=Mock(returncode=0))
        self.worker.shutdown = AsyncMock(side_effect=[RuntimeError("lost peer"), None])
        with self.assertRaisesRegex(RuntimeError, "lost peer"):
            await scene.finish(True)
        self.assertEqual(self.worker.shutdown.await_count, 2)
        self.assertNotIn("complete", scene.record)

    async def test_stalled_recovery_is_reaped(self):
        recovery = Mock(returncode=None, wait=AsyncMock(return_value=-9))
        self.worker.spawn = AsyncMock(return_value=recovery)
        self.worker.shutdown_timeout = 0.05
        stalled = asyncio.Event()

        async def shutdown():
            if self.worker.process is not recovery:
                raise RuntimeError("lost peer")
            stalled.set()
            await asyncio.Event().wait()

        self.worker.shutdown = shutdown
        with self.assertRaises(asyncio.TimeoutError):
            await self.worker.close()
        self.assertTrue(stalled.is_set())
        recovery.kill.assert_called_once()
        recovery.wait.assert_awaited_once()
        self.assertTrue(self.worker.home.exists())
