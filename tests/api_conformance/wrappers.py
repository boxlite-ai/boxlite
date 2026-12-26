"""Exercise the Python wrappers with a controlled execution below the SDK."""

import asyncio
import sys
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock

# Use the source packages without loading the extension or greenlet bridge.
# Each wrapper still drives the real exec, stream collection and wait path.
root = Path(__file__).resolve().parents[2] / "sdks/python/boxlite"
for name, path in (("boxlite", root), ("boxlite.sync_api", root / "sync_api")):
    package = ModuleType(name)
    package.__path__ = [str(path)]
    sys.modules[name] = package
sys.modules["boxlite.sync_api._sync_base"] = SimpleNamespace(SyncBase=object)

from boxlite.simplebox import SimpleBox
from boxlite.sync_api._simplebox import SyncSimpleBox


class WaitFailed(Exception):
    pass


async def chunks(last):
    yield "a"
    yield last


def check(wrapper_type, label, failure):
    close = AsyncMock()
    async def wait_for_result():
        close.assert_awaited_once()
        if failure:
            raise failure
        return SimpleNamespace(exit_code=7, error_message=None)

    wait = AsyncMock(side_effect=wait_for_result)
    execution = SimpleNamespace(
        stdin=lambda: SimpleNamespace(close=close),
        stdout=lambda: chunks("b"),
        stderr=lambda: chunks("b\n"),
        wait=wait,
    )
    box = SimpleNamespace(exec=AsyncMock(return_value=execution))
    wrapper = object.__new__(wrapper_type)
    wrapper._started = True
    wrapper._runtime = SimpleNamespace(_sync=asyncio.run)
    wrapper._box = box if wrapper_type is SimpleBox else SimpleNamespace(_box=box)
    try:
        result = wrapper.exec("command")
        if wrapper_type is SimpleBox:
            result = asyncio.run(result)
    except WaitFailed as error:
        assert error is failure
        print(f"CONFORMANCE wait.{label} pass")
    else:
        assert (result.stdout, result.stderr) == ("ab", "ab\n")
        assert result.error_message is None
        if failure:
            assert result.exit_code == -1
            print(f"CONFORMANCE wait.{label} minus-one")
        else:
            assert result.exit_code == 7
            print(f"CONFORMANCE chunks.{label} pass")
    box.exec.assert_awaited_once()
    close.assert_awaited_once()
    wait.assert_awaited_once()


for wrapper, label in ((SimpleBox, "python"), (SyncSimpleBox, "python-sync")):
    check(wrapper, label, None)
    check(wrapper, label, WaitFailed("lost result"))
    print(f"CONFORMANCE stdin.{label} pass")
