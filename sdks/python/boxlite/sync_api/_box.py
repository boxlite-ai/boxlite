"""
SyncBox - Synchronous wrapper for sync-capable Box operations.

Box metadata is intentionally available only through the async ``Box.info()`` API.
"""

from typing import TYPE_CHECKING, Literal, overload

from ._agents import SyncAgents
from ._mounts import SyncMountHandle

if TYPE_CHECKING:
    from ..boxlite import Box, BoxMetrics, BoxResources, SyncExecResult, TunnelOptions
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

    @overload
    def exec(
        self,
        cmd: str,
        args: list[str] | None = None,
        env: list[tuple[str, str]] | None = None,
        tty: bool = False,
        user: str | None = None,
        timeout_secs: float | None = None,
        cwd: str | None = None,
        sync: Literal[False] = False,
        max_output_bytes: None = None,
    ) -> "SyncExecution": ...

    @overload
    def exec(
        self,
        cmd: str,
        args: list[str] | None = None,
        env: list[tuple[str, str]] | None = None,
        tty: Literal[False] = False,
        user: str | None = None,
        timeout_secs: float | None = None,
        cwd: str | None = None,
        *,
        sync: Literal[True],
        max_output_bytes: int | None = None,
    ) -> "SyncExecResult": ...

    def exec(
        self,
        cmd: str,
        args: list[str] | None = None,
        env: list[tuple[str, str]] | None = None,
        tty: bool = False,
        user: str | None = None,
        timeout_secs: float | None = None,
        cwd: str | None = None,
        sync: bool = False,
        max_output_bytes: int | None = None,
    ) -> "SyncExecution | SyncExecResult":
        """
        Execute a command in the box.

        Args:
            cmd: Command to run (e.g., "echo", "python")
            args: Command arguments as list
            env: Environment variables as list of (key, value) tuples
            tty: Enable TTY mode for interactive sessions (not with sync=True)
            user: User to run as (format: <name|uid>[:<group|gid>])
            timeout_secs: Execution timeout in seconds (default: no timeout, or
                30.0 in 0.1..=300.0 when sync=True)
            cwd: Working directory inside the container
            sync: Wait for the command to finish and return its bounded output
            max_output_bytes: Per-stream capture limit in bytes when sync=True
                (1024..=10485760, default: 1 MiB)

        Returns:
            SyncExecution handle for streaming output and waiting for completion,
            or a finished SyncExecResult when sync=True.

        Example:
            execution = box.exec("echo", ["Hello, World!"])
            for line in execution.stdout():
                print(line)
            result = execution.wait()
            print(f"Exit code: {result.exit_code}")

            result = box.exec("echo", ["Hello, World!"], sync=True)
            print(result.stdout)
        """

        async def _exec():
            return await self._box.exec(
                cmd,
                args,
                env,
                tty,
                user=user,
                timeout_secs=timeout_secs,
                cwd=cwd,
                sync=sync,
                max_output_bytes=max_output_bytes,
            )

        result = self._sync(_exec())
        if sync:
            return result

        from ._execution import SyncExecution

        return SyncExecution(self._runtime, result)

    def stop(self) -> None:
        """Stop the box (preserves state for potential restart)."""
        self._sync(self._box.stop())

    def metrics(self) -> "BoxMetrics":
        """Get box metrics (CPU, memory usage, etc.)."""
        return self._sync(self._box.metrics())

    def resize(
        self,
        *,
        cpus: float | None = None,
        memory_mib: int | None = None,
        disk_size_gb: int | None = None,
    ) -> "BoxResources":
        """Resize CPU, memory, and/or root disk resources (or query current resources when all args are None)."""
        return self._sync(
            self._box.resize(
                cpus=cpus,
                memory_mib=memory_mib,
                disk_size_gb=disk_size_gb,
            )
        )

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
