"""Provider command contracts observed through BoxLite REST and the guest."""

import asyncio
import re

import pytest
from conftest import drain


async def completed(execution):
    async with asyncio.timeout(60):
        stdout, stderr = await drain(execution)
        return stdout, stderr, (await execution.wait()).exit_code


@pytest.mark.parametrize(
    ("command", "args", "expected", "timeout"),
    [
        pytest.param("echo", ["Hello, World!"], "Hello, World!\n", None, id="echo"),
        pytest.param("echo", ["!@#$%^&*()_+"], "!@#$%^&*()_+\n", None, id="special"),
        pytest.param(
            "echo", ["Hello,\nWorld!"], "Hello,\nWorld!\n", None, id="multiline"
        ),
        pytest.param("echo", ["Hello, World!"], "Hello, World!\n", 10, id="timeout"),
        pytest.param("python3", ["-c", "print(6 * 7)"], "42\n", None, id="python"),
        pytest.param("echo", ["$HOME"], "$HOME\n", None, id="literal"),
        pytest.param("printf", ["%s", "$(false)"], "$(false)", None, id="argv"),
    ],
)
async def test_provider_argv(box, command, args, expected, timeout):
    execution = await box.exec(command, args, timeout_secs=timeout)
    assert await completed(execution) == (expected, "", 0)


async def test_provider_broken_utf8(box):
    script = "import os; os.write(1, b'a' * 8191 + b'\\xe2')"
    execution = await box.exec("python3", ["-c", script])
    async with asyncio.timeout(30):
        # Inspect the SDK's decoding before the suite's drain helper can replace bytes.
        output = "".join([part async for part in execution.stdout()])
        assert (await execution.wait()).exit_code == 0
    assert output == "a" * 8191 + "\ufffd"


async def test_provider_scoped_env(box):
    script = "import os; print(os.getenv('PROBE_A'), os.getenv('PROBE_B'))"
    for env, expected in [
        (None, "None None\n"),
        ([("PROBE_A", "one"), ("PROBE_B", "two")], "one two\n"),
        (None, "None None\n"),
    ]:
        execution = await box.exec("python3", ["-c", script], env=env)
        assert await completed(execution) == (expected, "", 0)


@pytest.mark.parametrize(
    "payload",
    [
        pytest.param(b"Hello, World!", id="handle"),
        pytest.param(b"!@#$%^&*()_+", id="special"),
        pytest.param(b"Hello,\nWorld!", id="multiline"),
        pytest.param(b"input round trip\n", id="newline"),
    ],
)
async def test_provider_stdin(box, payload):
    async with asyncio.timeout(20):
        execution = await box.exec("cat")
        stdin = execution.stdin()
        await stdin.send_input(payload)
        await stdin.close()
        assert await completed(execution) == (payload.decode(), "", 0)


async def test_provider_kill(box):
    async with asyncio.timeout(20):
        execution = await box.exec("sh", ["-c", "echo ready; exec sleep 120"])
        stdout = execution.stdout()
        seen = ""
        async for chunk in stdout:
            seen += chunk
            if "ready\n" in seen:
                break
        assert seen == "ready\n"
        await execution.kill()
        assert (await execution.wait()).exit_code != 0
        assert execution.id() not in {
            item.execution_id for item in await box.executions().list()
        }


async def test_provider_pty(box):
    async with asyncio.timeout(30):
        execution = await box.exec("sh", tty=True, cwd="/", env=[("ABC", "123")])
        await execution.resize_tty(30, 100)
        await execution.stdin().send_input(
            b'printf \'\\npty-%s:%s:%s\\n\' 42 "$ABC" "$PWD"\nstty size\nexit\n'
        )
        stdout, _, code = await completed(execution)
    assert code == 0
    assert "pty-42:123:/" in stdout.splitlines()
    assert "30 100" in stdout


async def test_provider_early_pty(box):
    execution = await box.exec("sh", ["-c", "echo pty-early; exit 3"], tty=True)
    stdout, _, code = await completed(execution)
    assert stdout.splitlines() == ["pty-early"]
    assert code == 3


async def test_provider_nonzero(box):
    execution = await box.exec("sh", ["-c", "printf hello; printf warning >&2; exit 7"])
    assert await completed(execution) == ("hello", "warning", 7)


def _leading_notice_fragment(stream, received):
    # Rows use LF. A leading partial CRLF line can only be the end of a
    # guest notice cut by the replay window, possibly inside its byte count.
    fragment = re.match(rb"(?:[^\r\n]*\r)?\n", received)
    if not fragment or received.startswith(b"["):
        return 0
    normalized = re.sub(rb"[0-9]+ bytes\r\n$", b"1 bytes\r\n", fragment[0])
    assert f"[boxlite] {stream} output dropped 1 bytes\r\n".encode().endswith(normalized)
    return fragment.end()


def _assert_burst(stream, received, expected):
    notice = rb"\[boxlite\] " + stream.encode() + rb" output dropped ([1-9][0-9]*) bytes\r\n"
    gaps = list(re.finditer(notice, received))
    # Each guest notice stands in for the bytes it reports. Anchor the
    # retained output at EOF so a late attach can start partway through a row.
    accounted = len(received) + sum(int(gap[1]) - len(gap[0]) for gap in gaps)
    offset = len(expected) - accounted
    assert offset >= 0, (stream, offset)
    start = 0
    if offset:
        # Runner's streamBus evicts the prefix only after its backlog fills.
        assert len(received) >= 256 * 1024, (stream, len(received))
        start = _leading_notice_fragment(stream, received)
        offset += start

    for gap in gaps:
        data = received[start:gap.start()]
        assert expected.startswith(data, offset), (stream, offset)
        offset += len(data) + int(gap[1])
        assert offset <= len(expected), (stream, offset)
        start = gap.end()
    assert received[start:] == expected[offset:], (stream, offset)


@pytest.mark.parametrize("scenario", ["empty", "within-buffer", "burst", "burst-error"])
async def test_provider_stream_completion(box, scenario):
    code = 7 if scenario == "burst-error" else 0
    if scenario == "empty":
        assert await completed(await box.exec("true")) == ("", "", 0)
        return

    rows = 48 if scenario == "within-buffer" else 512
    script = """
import sys
for i in range(int(sys.argv[2])):
    print(f'out-{i:04d}-' + 'x' * 4096)
    print(f'err-{i:04d}-' + 'y' * 4096, file=sys.stderr)
sys.stdout.write('stdout-tail-你好')
sys.stderr.write('stderr-tail-世界')
sys.exit(int(sys.argv[1]))
"""
    execution = await box.exec("python3", ["-c", script, str(code), str(rows)])
    stdout, stderr, actual = await completed(execution)
    assert actual == code
    for name, output, prefix, char, tail in [
        ("stdout", stdout, "out", "x", "stdout-tail-你好"),
        ("stderr", stderr, "err", "y", "stderr-tail-世界"),
    ]:
        assert output.endswith(tail), name
        received = output.encode()
        body = "".join(f"{prefix}-{i:04d}-" + char * 4096 + "\n" for i in range(rows))
        expected = (body + tail).encode()
        if scenario == "within-buffer":
            assert received == expected, name
        else:
            _assert_burst(name, received, expected)
