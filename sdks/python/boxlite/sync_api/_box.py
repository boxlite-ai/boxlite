"""
SyncBox - Synchronous wrapper for sync-capable Box operations.

Box metadata is intentionally available only through the async ``Box.info()`` API.
"""

from collections.abc import Iterable, Iterator
from typing import TYPE_CHECKING

from ._agents import SyncAgents
from ._mounts import SyncMountHandle

if TYPE_CHECKING:
    from ..boxlite import Box, BoxMetrics, CopyOptions, SyncExecResult, TunnelOptions
    from ._boxlite import SyncBoxlite
    from ._execution import SyncExecution
    from ._executions import SyncExecutions
    from ._network import SyncNetworkHandle
    from ._ssh import SyncSshHandle


__all__ = ["SyncBox"]


class SyncBox:
    """
    Synchronous wrapper for Box.

    Provides synchronous lifecycle and execution methods. Uses greenlet fiber
    switching internally to bridge async operations. ``Box.info()`` is excluded
    because metadata retrieval is an async-only API.

    Usage:
        with SyncBoxlite.default() as runtime:
            box = runtime.create(BoxOptions(image="alpine:latest"))

            execution = box.exec("echo", ["Hello"])
            stdout = execution.stdout()

            for line in stdout:
                print(line)

            result = execution.wait()
            box.stop()
    """

    @property
    def agents(self) -> SyncAgents:
        """Get the agent namespace without starting the Box."""
        return SyncAgents(lambda: self)

    @property
    def mount(self) -> SyncMountHandle:
        """Get the runtime mount namespace without starting the box."""
        return SyncMountHandle(self)

    def __init__(
        self,
        runtime: "SyncBoxlite",
        box: "Box",
    ) -> None:
        """
        Create a SyncBox wrapper.

        Args:
            runtime: The SyncBoxlite runtime providing event loop and dispatcher
            box: The native Box object to wrap
        """
        from ._sync_base import SyncBase

        self._box = box
        self._runtime = runtime
        # Create a SyncBase helper for _sync() method
        self._sync_helper = SyncBase(box, runtime.loop, runtime.dispatcher_fiber)
        self._network = None
        self._ssh = None
        self._executions = None

    def _sync(self, coro):
        """Run async operation synchronously."""
        return self._sync_helper._sync(coro)

    def _create_tunnel(
        self,
        target: "tuple[str, int] | tuple[str, int, int, int]",
        options: "TunnelOptions | None" = None,
    ):
        """Establish a native tunnel handle for a TCP service."""
        return self._sync(self._box.network.tunnel(target, options))

    def _revoke_tunnel(self, port: int) -> None:
        """Revoke the tunnel for a service port."""
        self._sync(self._box.network.revoke_tunnel(port))

    @property
    def id(self) -> str:
        """Get the box ID."""
        return self._box.id

    @property
    def name(self) -> str | None:
        """Get the box name (if set)."""
        return self._box.name

    def start(self) -> None:
        """
        Start the box (initialize VM).

        For Configured boxes: initializes VM for the first time.
        For Stopped boxes: restarts the VM.

        This is idempotent - calling start() on a Running box is a no-op.
        Also called implicitly by exec() if the box is not running.
        """
        self._sync(self._box.start())

    def exec(
        self,
        cmd: str,
        args: list[str] | None = None,
        env: list[tuple[str, str]] | None = None,
        tty: bool = False,
    ) -> "SyncExecution":
        """
        Execute a command in the box.

        Args:
            cmd: Command to run (e.g., "echo", "python")
            args: Command arguments as list
            env: Environment variables as list of (key, value) tuples
            tty: Enable TTY mode for interactive sessions

        Returns:
            SyncExecution handle for streaming output and waiting for completion.

        Example:
            execution = box.exec("echo", ["Hello, World!"])
            for line in execution.stdout():
                print(line)
            result = execution.wait()
            print(f"Exit code: {result.exit_code}")
        """
        from ._execution import SyncExecution

        # Run the async exec and get the Execution handle
        execution = self._sync(self._box.exec(cmd, args, env, tty))
        return SyncExecution(self._runtime, execution)

    def exec_sync(
        self,
        command: str,
        args: list[str] | None = None,
        env: list[tuple[str, str]] | None = None,
        user: str | None = None,
        timeout_secs: float | None = None,
        cwd: str | None = None,
        max_output_bytes: int | None = None,
    ) -> "SyncExecResult":
        """
        Execute a non-interactive command synchronously and return bounded output.

        Args:
            command: Command to run
            args: Command arguments as list
            env: Environment variables as list of (key, value) tuples
            user: User to run as
            timeout_secs: Execution timeout in seconds (0.1..=300.0, default: 30.0)
            cwd: Working directory inside the container
            max_output_bytes: Per-stream capture limit in bytes (1024..=10485760, default: 1 MiB)

        Returns:
            SyncExecResult with exit_code, stdout, stderr, truncation flags, and error_message.
        """

        async def _exec_sync():
            return await self._box.exec_sync(
                command,
                args=args,
                env=env,
                user=user,
                timeout_secs=timeout_secs,
                cwd=cwd,
                max_output_bytes=max_output_bytes,
            )

        return self._sync(_exec_sync())

    def stop(self) -> None:
        """Stop the box (preserves state for potential restart)."""
        self._sync(self._box.stop())

    def copy_in_stream(
        self,
        stream: Iterable[bytes],
        container_dest: str,
        options: "CopyOptions | None" = None,
    ) -> None:
        """Stream a tar archive from an iterable of byte chunks into the container."""
        if isinstance(stream, (bytes, bytearray, memoryview, str)):
            raise TypeError("stream must be chunks, not a single bytes/str object")
        writer = self._sync(self._box.open_copy_in(container_dest, options))
        try:
            for chunk in stream:
                if chunk:
                    self._sync(writer.write(chunk))
            self._sync(writer.close())
        except BaseException:
            self._sync(writer.abort())
            raise

    def copy_out_stream(
        self, container_src: str, options: "CopyOptions | None" = None
    ) -> Iterator[bytes]:
        """Stream a tar archive of container files/directories as byte chunks."""
        stream = self._sync(self._box.copy_out_stream(container_src, options))

        def _iter() -> Iterator[bytes]:
            try:
                while True:
                    yield self._sync(stream.__anext__())
            except StopAsyncIteration:
                return
            finally:
                if self._runtime.loop.is_running():
                    self._sync(stream.close())

        return _iter()

    def metrics(self) -> "BoxMetrics":
        """Get box metrics (CPU, memory usage, etc.)."""
        return self._sync(self._box.metrics())

    @property
    def network(self) -> "SyncNetworkHandle":
        """Get the box-scoped network handle."""
        if self._network is None:
            from ._network import SyncNetworkHandle

            self._network = SyncNetworkHandle(self)
        return self._network

    def executions(self) -> "SyncExecutions":
        """Get the live execution namespace without starting the box."""
        from ._executions import SyncExecutions

        if self._executions is None:
            self._executions = SyncExecutions(lambda: self)
        return self._executions

    @property
    def ssh(self) -> "SyncSshHandle":
        """Get the box's SSH control handle."""
        from ._ssh import SyncSshHandle

        if self._ssh is None:
            self._ssh = SyncSshHandle(self)
        return self._ssh

    def tunnel(
        self,
        target: "tuple[str, int] | tuple[str, int, int, int]",
        options: "TunnelOptions | None" = None,
    ):
        """Prepare a one-shot tunnel to a TCP service inside this box."""
        return self.network.tunnel(target, options)

    # Context manager support
    def __enter__(self) -> "SyncBox":  # noqa: PYI034 - typing.Self needs 3.11+; project supports 3.10+
        """Enter context - starts the box."""
        self._sync(self._box.__aenter__())
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        """Exit context - stops the box."""
        self._sync(self._box.__aexit__(exc_type, exc_val, exc_tb))
