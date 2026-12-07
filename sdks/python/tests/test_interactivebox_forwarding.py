"""
Unit tests: InteractiveBox output forwarders must report stream failures.

The bug this guards against: the stdout and stderr forwarders logged a
stream failure with ``logger.error(..., file=sys.stderr)``. ``Logger.error``
does not accept ``file``, so the handler raised ``TypeError`` and the
original error never reached the log.

The forwarders only read an async iterator and write to ``sys.stdout`` or
``sys.stderr``, so they run here without a VM.
"""

from __future__ import annotations

import logging

import pytest

from boxlite.interactivebox import InteractiveBox


class _FailingStream:
    """Async iterator that fails on the first read, like a broken stream."""

    def __aiter__(self):
        return self

    async def __anext__(self):
        raise RuntimeError("stream broke")


def _box_with_streams(stdout=None, stderr=None) -> InteractiveBox:
    # Bypass VM construction: only the forwarding state is needed.
    box = object.__new__(InteractiveBox)
    box._stdout = stdout
    box._stderr = stderr
    return box


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("forwarder", "stream_attr", "message"),
    [
        ("_forward_output", "stdout", "Error forwarding output: stream broke"),
        ("_forward_stderr", "stderr", "Error forwarding stderr: stream broke"),
    ],
)
async def test_forwarder_logs_stream_failure(caplog, forwarder, stream_attr, message):
    box = _box_with_streams(**{stream_attr: _FailingStream()})

    with caplog.at_level(logging.ERROR, logger="boxlite.interactivebox"):
        await getattr(InteractiveBox, forwarder)(box)

    assert any(message in record.getMessage() for record in caplog.records), (
        f"{forwarder} did not log the stream failure; records: "
        f"{[record.getMessage() for record in caplog.records]!r}"
    )
