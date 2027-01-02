import assert from 'node:assert/strict'
import { createHash, randomBytes } from 'node:crypto'

// Each pending read has a deadline and releases its timer on completion.
export async function read(socket, size) {
  let timer
  try {
    return await Promise.race([
      socket.read(size),
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error('tunnel read timed out')), 10_000)
      }),
    ])
  } finally {
    clearTimeout(timer)
  }
}

function readFailure(context, cause) {
  // A stalled or failed close can hide the exception. Log only fixture metadata before cleanup.
  console.error(`Tunnel read failed: ${context}`)
  return new Error(`${context}: ${cause.message}`, { cause })
}

export async function readHttp(socket, { request, expectedBody }) {
  let response = Buffer.alloc(0)
  let bodyStart
  let declared
  try {
    for (;;) {
      const chunk = await read(socket, 64 * 1024)
      if (!chunk.length) throw new Error('tunnel closed before the complete HTTP response')
      response = Buffer.concat([response, chunk])
      assert(response.length <= 8 * 1024 * 1024, 'HTTP response exceeds probe limit')
      if (bodyStart === undefined) {
        const boundary = response.indexOf('\r\n\r\n')
        if (boundary < 0) {
          assert(response.length <= 65536, 'HTTP headers exceed probe limit')
          continue
        }
        bodyStart = boundary + 4
        const headers = response.subarray(0, boundary).toString('latin1')
        assert(/^HTTP\/1\.[01] 200 /.test(headers), 'guest HTTP status was not 200')
        const lengths = [...headers.matchAll(/^content-length:\s*(\d+)\s*$/gim)]
        assert.equal(lengths.length, 1, 'expected one Content-Length')
        declared = Number(lengths[0][1])
        assert(bodyStart + declared <= 8 * 1024 * 1024, 'declared response exceeds probe limit')
      }
      if (response.length < bodyStart + declared) continue
      assert.equal(response.length, bodyStart + declared, 'unexpected bytes after HTTP response')
      assert(response.subarray(bodyStart).equals(expectedBody), 'guest HTTP body mismatch')
      return response
    }
  } catch (cause) {
    const received = bodyStart === undefined ? 0 : response.length - bodyStart
    throw readFailure(`${request}: declared=${declared ?? 'unknown'} received=${received}`, cause)
  }
}

async function readWebSocket(socket, size, phase) {
  try {
    const chunk = await read(socket, size)
    assert(chunk.length, `WebSocket closed before ${phase}`)
    return chunk
  } catch (cause) {
    throw readFailure(`GET /ws: ${phase}`, cause)
  }
}

export async function websocketEcho(socket, marker) {
  const key = randomBytes(16).toString('base64')
  await socket.write(
    Buffer.from(
      'GET /ws HTTP/1.1\r\nHost: tunnel.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n' +
        `Sec-WebSocket-Key: ${key}\r\nSec-WebSocket-Version: 13\r\n\r\n`,
    ),
  )
  let headers = Buffer.alloc(0)
  while (!headers.includes('\r\n\r\n')) {
    const chunk = await readWebSocket(socket, 4096, 'upgrade')
    headers = Buffer.concat([headers, chunk])
    assert(headers.length <= 65536, 'WebSocket headers exceed probe limit')
  }
  const text = headers.toString('latin1')
  assert.match(text, /^HTTP\/1\.1 101 /)
  const accept = createHash('sha1')
    .update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11')
    .digest('base64')
  assert.equal(text.match(/^sec-websocket-accept:\s*(.*)$/im)?.[1].trim(), accept)
  const payload = Buffer.from('node-ws')
  const mask = randomBytes(4)
  await socket.write(
    Buffer.concat([
      Buffer.from([0x81, 0x80 | payload.length]),
      mask,
      Buffer.from(payload.map((value, index) => value ^ mask[index % 4])),
    ]),
  )
  async function exact(size) {
    let bytes = Buffer.alloc(0)
    while (bytes.length < size) {
      const chunk = await readWebSocket(socket, size - bytes.length, 'echo')
      bytes = Buffer.concat([bytes, chunk])
    }
    return bytes
  }
  const frame = await exact(2)
  assert.equal(frame[0], 0x81, 'expected a final text frame')
  assert(frame[1] < 126, 'unexpected echo frame length or mask')
  assert.equal((await exact(frame[1])).toString(), `${marker}:node-ws`, 'WebSocket echo mismatch')
}
