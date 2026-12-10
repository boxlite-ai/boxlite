"""Regression tests for interactive terminal forwarding diagnostics."""

import logging

import pytest

from boxlite.interactivebox import InteractiveBox


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("forwarder", "stream", "message"),
    [
        ("_forward_output", "_stdout", "Error forwarding output: stream closed"),
        ("_forward_stderr", "_stderr", "Error forwarding stderr: stream closed"),
    ],
)
async def test_forwarder_logs_stream_error(caplog, forwarder, stream, message):
    async def failing_stream():
        raise RuntimeError("stream closed")
        yield  # Make this an async iterator without producing output.

    box = object.__new__(InteractiveBox)
    setattr(box, stream, failing_stream())

    with caplog.at_level(logging.ERROR, logger="boxlite.interactivebox"):
        await getattr(box, forwarder)()

    assert caplog.record_tuples == [("boxlite.interactivebox", logging.ERROR, message)]
