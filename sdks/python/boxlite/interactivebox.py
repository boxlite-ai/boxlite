"""
InteractiveBox - Interactive terminal sessions with PTY support.

Provides automatic PTY-based interactive sessions, similar to `docker exec -it`.
"""

import asyncio
import logging
import os
import sys
import termios
import tty
from typing import TYPE_CHECKING, Optional

from ._usage import usage
from .simplebox import SimpleBox

if TYPE_CHECKING:
    from .boxlite import Boxlite

# Configure logger
logger = logging.getLogger("boxlite.interactivebox")


class InteractiveBox(SimpleBox):
    """
    Interactive box with automatic PTY and terminal forwarding.

    When used as a context manager, automatically:
    1. Auto-detects terminal size (for PTY)
    2. Starts a shell with PTY
    3. Sets local terminal to cbreak mode
    4. Forwards stdin/stdout bidirectionally
    5. Restores terminal mode on exit

    Example:
        async with InteractiveBox(image="alpine:latest") as box:
            # You're now in an interactive shell!
            # Type commands, see output in real-time
            # Type "exit" to close
            pass
    """

    def __init__(
        self,
        image: str,
        shell: str = "/bin/sh",
        tty: bool | None = None,
        memory_mib: int | None = None,
        cpus: float | None = None,
        runtime: Optional["Boxlite"] = None,
        name: str | None = None,
        auto_remove: bool = True,
        **kwargs,
    ):
        """
        Create interactive box.

        Args:
            image: Container image to use
            shell: Shell to run (default: /bin/sh)
            tty: Control terminal I/O forwarding behavior:
                - None (default): Auto-detect - forward I/O if stdin is a TTY
                - True: Force I/O forwarding (manual interactive mode)
                - False: No I/O forwarding (programmatic control only)
            memory_mib: Memory limit in MiB
            cpus: Number of CPU cores
            runtime: Optional runtime instance (uses global default if None)
            name: Optional name for the box (must be unique)
            auto_remove: Remove box when stopped (default: True)
            **kwargs: Additional configuration options (working_dir, env)
        """
        # Initialize base class (handles runtime, BoxOptions, _box, _started)
        super().__init__(
            image=image,
            memory_mib=memory_mib,
            cpus=cpus,
            runtime=runtime,
            name=name,
            auto_remove=auto_remove,
            **kwargs,
        )

        # InteractiveBox-specific config
        self._shell = shell
        self._env = kwargs.get("env", [])

        # Determine TTY mode: None = auto-detect, True = force, False = disable
        self._tty = sys.stdin.isatty() if tty is None else tty

        # Interactive state
        self._old_tty_settings = None
        self._io_task = None
        self._execution = None
        self._stdin = None
        self._stdout = None
        self._stderr = None
        self._exited = None  # Event to signal process exit
        self._error_message = None  # Diagnostic from unexpected process death

    # id property inherited from SimpleBox

    @usage("sdk.interactivebox.open")
    async def __aenter__(self):
        """Start box and enter interactive TTY session."""
        if self._started:
            return self

        # Create and start box (via parent)
        await super().__aenter__()

        # Start shell with PTY
        self._execution = await self._start_interactive_shell()

        # Get stdin/stdout/stderr ONCE (can only be called once due to .take())
        self._stdin = self._execution.stdin()
        self._stdout = self._execution.stdout()
        self._stderr = self._execution.stderr()

        # Only set cbreak mode and start forwarding if tty=True
        if self._tty:
            stdin_fd = sys.stdin.fileno()
            self._old_tty_settings = termios.tcgetattr(stdin_fd)
            tty.setraw(sys.stdin.fileno(), when=termios.TCSANOW)

            # Create exit event for graceful shutdown
            self._exited = asyncio.Event()

            # Start bidirectional I/O forwarding using gather (more Pythonic)
            self._io_task = asyncio.gather(
                self._forward_stdin(),
                self._forward_output(),
                self._forward_stderr(),
                self._wait_for_exit(),
                return_exceptions=True,
            )
        else:
            # No I/O forwarding, just wait for execution
            self._io_task = self._wait_for_exit()

        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        # Restore terminal settings
        if self._old_tty_settings is not None:
            try:
                termios.tcsetattr(
                    sys.stdin.fileno(), termios.TCSADRAIN, self._old_tty_settings
                )
            except Exception as e:  # noqa: BLE001 - terminal restore must not raise during exit
                logger.error(f"Caught exception on TTY settings: {e}")

        """Exit interactive session and restore terminal."""
        # Wait for I/O task to complete (or cancel if needed)
        if hasattr(self, "_io_task") and self._io_task is not None:
            try:
                # Give it a moment to finish naturally
                await asyncio.wait_for(self._io_task, timeout=3)
                logger.info("Closing interactive shell (I/O tasks finished).")
                self._io_task = None
            except asyncio.TimeoutError:
                # If it doesn't finish, that's ok - box is shutting down anyway
                logger.error("Timeout waiting for I/O tasks to finish, cancelling...")
            except Exception as e:  # noqa: BLE001 - exit path must not raise on cleanup failure
                logger.error(f"Caught exception on exit: {e}")

        # Print diagnostic after terminal is restored (clean output guaranteed)
        if self._error_message:
            print(f"\n{self._error_message}", file=sys.stderr)

        # Shutdown box (via parent)
        return await super().__aexit__(exc_type, exc_val, exc_tb)

    @usage("sdk.interactivebox.wait")
    async def wait(self):
        result = await self._execution.wait()
        if result.error_message:
            self._error_message = result.error_message

    async def _start_interactive_shell(self):
        """Start shell with PTY (internal)."""
        # Execute shell with PTY using simplified boolean API
        # Terminal size is auto-detected (like Docker)
        execution = await self._box.exec(
            self._shell,
            args=[],
            env=self._env,
            tty=True,  # Simple boolean - auto-detects terminal size
        )

        return execution

    async def _forward_stdin(self):
        """Forward stdin to PTY (internal)."""
        try:
            if self._stdin is None:
                return

            # Forward stdin in chunks
            loop = asyncio.get_event_loop()
            while not self._exited.is_set():
                # Read from stdin with timeout to check exit event
                try:
                    read_task = loop.run_in_executor(
                        None, os.read, sys.stdin.fileno(), 1024
                    )
                    # Wait for either stdin data or exit event
                    done, pending = await asyncio.wait(
                        [
                            asyncio.ensure_future(read_task),
                            asyncio.ensure_future(self._exited.wait()),
                        ],
                        return_when=asyncio.FIRST_COMPLETED,
                    )

                    # Cancel pending tasks
                    for task in pending:
                        task.cancel()

                    # Check if we exited
                    if self._exited.is_set():
                        logger.info("Closing interactive shell (stdin forwarding).")
                        break

                    # Get the data from completed read task
                    for task in done:
                        if task.exception() is None:
                            data = task.result()
                            if isinstance(data, bytes) and data:
                                await self._stdin.send_input(data)
                            elif not data:
                                # EOF
                                return

                except asyncio.CancelledError:
                    break

        except asyncio.CancelledError:
            logger.info("Cancelling interactive shell (stdin forwarding).")
        except Exception as e:  # noqa: BLE001 - background forwarder task must not crash silently
            logger.error(f"Caught exception on stdin: {e}")

    async def _forward_output(self):
        """Forward PTY output to stdout (internal)."""
        try:
            if self._stdout is None:
                return

            # Forward all output to stdout
            async for chunk in self._stdout:
                # Write directly to stdout (bypass print buffering)
                if isinstance(chunk, bytes):
                    sys.stdout.buffer.write(chunk)
                else:
                    sys.stdout.buffer.write(chunk.encode("utf-8", errors="replace"))
                sys.stdout.buffer.flush()

            logger.info("\nOutput forwarding ended.")

        except asyncio.CancelledError:
            logger.error("Cancelling interactive shell (stdout forwarding).")
        except Exception as e:  # noqa: BLE001 - background forwarder task must not crash silently
            logger.error(f"Error forwarding output: {e}")

    async def _forward_stderr(self):
        """Forward PTY stderr to stderr (internal)."""
        try:
            if self._stderr is None:
                return

            # Forward all error output to stderr
            async for chunk in self._stderr:
                # Write directly to stderr (bypass print buffering)
                if isinstance(chunk, bytes):
                    sys.stderr.buffer.write(chunk)
                else:
                    sys.stderr.buffer.write(chunk.encode("utf-8", errors="replace"))
                sys.stderr.buffer.flush()

            logger.info("\nStderr forwarding ended.")

        except asyncio.CancelledError:
            logger.error("Cancelling interactive shell (stderr forwarding).")
        except Exception as e:  # noqa: BLE001 - background forwarder task must not crash silently
            logger.error(f"Error forwarding stderr: {e}")

    async def _wait_for_exit(self):
        """Wait for the shell to exit (internal)."""
        try:
            result = await self._execution.wait()
            if result.error_message:
                self._error_message = result.error_message
        except Exception as e:  # noqa: BLE001 - cleanup will happen in __aexit__ regardless
            logger.debug(f"Error waiting for exit: {e}")
        finally:
            # Signal other tasks to stop
            if self._exited:
                self._exited.set()
