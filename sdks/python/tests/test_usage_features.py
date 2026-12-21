from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from boxlite.codebox import CodeBox


@pytest.mark.asyncio
async def test_script_records_outer_operation_and_resets_after_failure(tmp_path):
    keys = []
    box = CodeBox.__new__(CodeBox)
    box._runtime = SimpleNamespace(_record_usage=keys.append)
    box.exec = AsyncMock(return_value=SimpleNamespace(stdout="ok"))
    script = tmp_path / "test.py"
    with pytest.raises(FileNotFoundError):
        await box.run_script(str(script))
    script.write_text("pass")
    assert await box.run_script(str(script)) == "ok"
    assert await box.run("pass") == "ok"
    assert keys == ["sdk.codebox.run_script", "sdk.codebox.run"]
