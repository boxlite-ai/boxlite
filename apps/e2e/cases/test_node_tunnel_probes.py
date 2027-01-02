"""Exercise Node's tunnel read failures without a native SDK or cloud credentials."""

from pathlib import Path
import shutil
import subprocess

import pytest


@pytest.fixture(autouse=True)
def verify_runner_saw_all_boxes():
    yield  # These probes use an in-memory socket.


def _node_probe(check):
    if not shutil.which("node"):
        pytest.skip("Node is required to verify its tunnel probe")
    helper = Path(__file__).parents[1] / "sdks/node/tunnel-probes.mjs"
    setup = r'''
import assert from 'node:assert/strict'
const { readHttp, websocketEcho } = await import(process.argv[2])
const headers = 'HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r'
const tls = new Error('peer closed connection without sending TLS close_notify')
function socket(...chunks) {
  return { write: async () => {}, read: async () => {
    assert(chunks.length, 'unexpected read')
    const chunk = chunks.shift()
    if (chunk instanceof Error) throw chunk
    return Buffer.from(chunk)
  }}
}
const probe = (...chunks) => readHttp(socket(...chunks), {
  request: 'GET /slow', expectedBody: Buffer.from('guest:xx'),
})
'''
    result = subprocess.run(
        ["node", "--input-type=module", "-", helper.as_uri()],
        input=setup + check, text=True, capture_output=True, timeout=20,
    )
    assert result.returncode == 0, result.stderr


def test_network_harness_node_partial_headers():
    _node_probe(r'''
await assert.rejects(probe(headers, ''), /GET \/slow: declared=unknown received=0.*closed before/)
''')


def test_network_harness_node_partial_body():
    _node_probe(r'''
await assert.rejects(probe(headers, '\ngue', 'st', tls), error => {
  assert.match(error.message, /GET \/slow: declared=8 received=5.*close_notify/)
  assert.equal(error.cause, tls)
  return true
})
''')


def test_network_harness_node_read_timeout():
    _node_probe(r'''
const schedule = globalThis.setTimeout
globalThis.setTimeout = callback => schedule(callback, 0)
const stalled = { read: () => new Promise(() => {}) }
await assert.rejects(readHttp(stalled, {request: 'POST /', expectedBody: Buffer.from('guest')}),
  /POST \/: declared=unknown received=0.*timed out/)
''')


def test_network_harness_node_complete_body_before_shutdown():
    _node_probe(r'''
await probe(headers, '\ngue', 'st:xx', tls)
await assert.rejects(probe(headers, '\nguest:xy', tls), /GET \/slow: declared=8 received=8.*body mismatch/)
''')


def test_network_harness_node_websocket_read_failure():
    _node_probe(r'''
await assert.rejects(websocketEcho(socket(tls), 'guest'), /GET \/ws.*upgrade.*close_notify/)
''')
