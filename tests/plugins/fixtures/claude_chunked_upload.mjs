import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync, openSync, writeSync, closeSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = resolve(fileURLToPath(new URL('../../..', import.meta.url)))
const PLUGIN_ROOT = join(REPO_ROOT, 'plugins/boxlite')

// The host loads the mod as ESM even though this repository defaults to CommonJS.
const source = readFileSync(join(PLUGIN_ROOT, 'hooks/transfer.js'))
const {register} = await import('data:text/javascript;base64,' + source.toString('base64'))
let upload
register((event, filter, handler) => {
  if (event === 'tool.run' && filter.tool === 'mcp__boxlite__upload') upload = handler
  return Promise.resolve()
})
assert.ok(upload, 'upload handler must be registered')

function createProcessHost({fragmentPattern = null, onSpawn = null, overridePackChunks = null} = {}) {
  const spawned = []
  return {
    spawned,
    spawn({argv, input}) {
      const op = argv[5]
      const record = {argv, op, returned: false}
      spawned.push(record)
      if (onSpawn) onSpawn(record)
      if (overridePackChunks && op === 'pack-chunks') {
        return overridePackChunks(record)
      }

      const child = spawn(argv[0], argv.slice(1), {stdio: ['pipe', 'pipe', 'pipe']})
      if (input !== undefined) child.stdin.end(input)
      else child.stdin.end()

      const queue = []
      const waiters = []
      let closed = false
      let exitCode = null
      let patternIdx = 0

      function push(event) {
        if (waiters.length > 0) waiters.shift()(event)
        else queue.push(event)
      }

      function enqueueStdout(text) {
        if (!fragmentPattern) {
          push({done: false, value: {stream: 'stdout', text}})
          return
        }
        let pos = 0
        while (pos < text.length) {
          const step = fragmentPattern[patternIdx % fragmentPattern.length]
          patternIdx += 1
          if (step === 0) {
            push({done: false, value: {stream: 'stdout', text: ''}})
            continue
          }
          push({done: false, value: {stream: 'stdout', text: text.slice(pos, pos + step)}})
          pos += step
        }
      }

      child.stdout.setEncoding('utf8')
      child.stderr.setEncoding('utf8')
      child.stdout.on('data', chunk => enqueueStdout(chunk))
      child.stderr.on('data', chunk => push({done: false, value: {stream: 'stderr', text: chunk}}))
      child.on('close', code => {
        closed = true
        exitCode = code ?? 1
        push({done: true, value: {code: exitCode}})
      })

      return {
        async next() {
          if (queue.length > 0) return queue.shift()
          if (closed) return {done: true, value: {code: exitCode}}
          return new Promise(resolveWaiter => waiters.push(resolveWaiter))
        },
        async return() {
          record.returned = true
          if (!closed) {
            child.kill('SIGTERM')
            await new Promise(resolveClose => {
              if (closed) resolveClose()
              else child.once('close', () => resolveClose())
            })
          }
          return {done: true, value: undefined}
        },
      }
    },
  }
}

function makeTempDir() {
  return mkdtempSync(join(tmpdir(), 'boxlite-claude-upload-'))
}

const workDir = makeTempDir()
try {
  // Prepare a small directory fixture and a > 8 MiB file fixture.
  const smallDir = join(workDir, 'small')
  mkdirSync(join(smallDir, 'nested'), {recursive: true})
  writeFileSync(join(smallDir, 'hello.txt'), 'hello claude\n')
  writeFileSync(join(smallDir, 'nested/data.bin'), Buffer.alloc(12000, 0x41))

  const bigFile = join(workDir, 'over-8mib.bin')
  {
    const fd = openSync(bigFile, 'w')
    writeSync(fd, Buffer.from('HEAD'.repeat(1024)), 0, 4096, 0)
    writeSync(fd, Buffer.from('TAIL'.repeat(31)), 0, 124, 9 * 1024 * 1024)
    closeSync(fd)
  }

  // Compute expected tar for smallDir using archive_worker.py pack.
  const expectedSmallTar = await (async () => {
    const procHost = createProcessHost()
    const proc = procHost.spawn({
      argv: ['python3', '-E', '-s', '-B', join(PLUGIN_ROOT, 'skills/boxlite/scripts/archive_worker.py'), 'pack', smallDir],
    })
    const out = []
    for (;;) {
      const ev = await proc.next()
      if (ev.done) {
        assert.equal(ev.value.code, 0)
        break
      }
      if (ev.value.stream === 'stdout') out.push(ev.value.text)
    }
    return Buffer.from(out.join(''), 'base64')
  })()

  // 1. Multi-chunk streaming upload over 8 MiB with sequential backpressure and 1 MiB cap.
  {
    const calls = []
    const receivedChunks = []
    let offset = 0
    let inFlightAppend = false
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(connection, tool, input) {
          assert.equal(connection, 'conn-1')
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          calls.push({tool, op, input})
          if (op === 'createFileUpload') {
            assert.deepEqual(input.arguments, {
              box_id: 'box-1',
              body: {path: '/workspace/over-8mib.bin', overwrite: true},
            })
            return {isError: false, structuredContent: {upload_id: 'up-big', chunk_size_bytes: 2 * 1024 * 1024}}
          }
          if (op === 'appendFileUploadChunk') {
            assert.equal(inFlightAppend, false, 'append calls must be sequential')
            inFlightAppend = true
            await new Promise(r => setTimeout(r, 1))
            inFlightAppend = false
            assert.equal(input.arguments.box_id, 'box-1')
            assert.equal(input.arguments.upload_id, 'up-big')
            assert.equal(input.arguments['Upload-Offset'], offset)
            const raw = Buffer.from(input.arguments.body_base64, 'base64')
            assert.ok(raw.length > 0 && raw.length <= 1024 * 1024)
            receivedChunks.push(raw)
            offset += raw.length
            return {isError: false, structuredContent: {upload_offset: offset}}
          }
          if (op === 'completeFileUpload') {
            assert.deepEqual(input.arguments, {
              box_id: 'box-1',
              upload_id: 'up-big',
              body: {total_bytes: offset},
            })
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected MCP call: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: bigFile,
      remote_destination: '/workspace/over-8mib.bin',
    })
    assert.equal(res.deny, undefined)
    assert.deepEqual(JSON.parse(res.result), {
      operation: 'upload',
      status: 'completed',
      box_id: 'box-1',
      destination: '/workspace/over-8mib.bin',
    })
    assert.equal(calls[0].op, 'createFileUpload')
    assert.equal(calls[calls.length - 1].op, 'completeFileUpload')
    assert.ok(receivedChunks.length >= 9, 'expected >= 9 chunks for > 8 MiB file')
    assert.ok(receivedChunks.slice(0, -1).every(c => c.length === 1024 * 1024))
    assert.ok(Buffer.concat(receivedChunks).length > 8 * 1024 * 1024)
    assert.deepEqual(procHost.spawned.map(s => s.op), ['check-source', 'pack-chunks'])
    assert.equal(procHost.spawned[1].argv[7], String(1024 * 1024))
    assert.ok(procHost.spawned.every(s => s.returned))
  }

  // 2. Arbitrary stdout fragmentation boundaries (1-byte splits, multi-line chunks, empty events, text-only JSON).
  for (const pattern of [[1], [0, 3, 7, 1, 19, 10000, 2]]) {
    const receivedChunks = []
    let offset = 0
    const procHost = createProcessHost({fragmentPattern: pattern})
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          if (op === 'createFileUpload') {
            return {
              isError: false,
              content: [{type: 'text', text: JSON.stringify({upload_id: 'up-frag', chunk_size_bytes: 4096})}],
            }
          }
          if (op === 'appendFileUploadChunk') {
            assert.equal(input.arguments['Upload-Offset'], offset)
            const raw = Buffer.from(input.arguments.body_base64, 'base64')
            assert.ok(raw.length > 0 && raw.length <= 4096)
            receivedChunks.push(raw)
            offset += raw.length
            return {isError: false, content: [{type: 'text', text: JSON.stringify({upload_offset: offset})}]}
          }
          if (op === 'completeFileUpload') {
            assert.equal(input.arguments.body.total_bytes, expectedSmallTar.length)
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected MCP call: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.equal(res.deny, undefined)
    assert.ok(receivedChunks.length > 3)
    assert.deepEqual(Buffer.concat(receivedChunks), expectedSmallTar)
    assert.ok(procHost.spawned.every(s => s.returned))
  }

  // 3. upload_offset mismatch and malformed acks trigger cancelFileUpload, clean up child, and never fall back.
  for (const [label, ackReply, cancelFails] of [
    ['wrong-offset', {isError: false, structuredContent: {upload_offset: 123}}, false],
    ['wrong-offset-cancel-fail', {isError: false, structuredContent: {upload_offset: 123}}, true],
    ['bool-offset', {isError: false, structuredContent: {upload_offset: true}}, false],
    ['string-offset', {isError: false, structuredContent: {upload_offset: '4096'}}, false],
    ['missing-offset', {isError: false, structuredContent: {}}, false],
    ['malformed-json-ack', {isError: false, content: [{type: 'text', text: 'not-json'}]}, false],
  ]) {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') {
            return {isError: false, structuredContent: {upload_id: 'up-err', chunk_size_bytes: 4096}}
          }
          if (op === 'appendFileUploadChunk') return ackReply
          if (op === 'cancelFileUpload') {
            assert.deepEqual(input.arguments, {box_id: 'box-1', upload_id: 'up-err'})
            if (cancelFails) throw new Error('cancel network down')
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected op in ' + label + ': ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.ok(res.deny, label + ' must deny')
    assert.match(res.deny, /upload_offset|offset acknowledgment/)
    assert.deepEqual(ops, ['createFileUpload', 'appendFileUploadChunk', 'cancelFileUpload'])
    assert.ok(procHost.spawned.every(s => s.returned), label + ' must return child process')
  }

  // 4. 501 / file_upload_chunks_unavailable / unknown operation fall back to legacy pack + uploadFiles.
  for (const unavailableReply of [
    {isError: true, structuredContent: {statusCode: 501, error: {code: 'file_upload_chunks_unavailable'}}},
    {isError: true, content: [{type: 'text', text: 'HTTP 501'}]},
    {isError: true, content: [{type: 'text', text: JSON.stringify({statusCode: 501, message: 'private detail'})}]},
    {isError: true, structuredContent: {code: 'file_upload_chunks_unavailable'}},
    {isError: true, content: [{type: 'text', text: JSON.stringify({code: 'file_upload_chunks_unavailable'})}]},
    {isError: true, content: [{type: 'text', text: 'Unknown operationId: createFileUpload'}]},
    {isError: true, content: [{type: 'text', text: 'Unknown operation: createFileUpload'}]},
  ]) {
    const ops = []
    let uploadedTar = null
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') return unavailableReply
          if (op === 'uploadFiles') {
            assert.equal(input.box_id, 'box-1')
            assert.equal(input.path, '/workspace/small')
            uploadedTar = Buffer.from(input.body_base64, 'base64')
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected op on fallback: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.equal(res.deny, undefined)
    assert.deepEqual(ops, ['createFileUpload', 'uploadFiles'])
    assert.deepEqual(procHost.spawned.map(s => s.op), ['check-source', 'pack'])
    assert.deepEqual(uploadedTar, expectedSmallTar)
  }

  // Fallback on > 8 MiB file stops in legacy pack before calling uploadFiles.
  {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') {
            return {isError: true, structuredContent: {statusCode: 501}}
          }
          throw new Error('uploadFiles must not be called over 8 MiB: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: bigFile,
      remote_destination: '/workspace/big',
    })
    assert.match(res.deny, /8 MiB/)
    assert.deepEqual(ops, ['createFileUpload'])
  }

  // 5. 403 / 404 / 409 / 429 on createFileUpload NEVER fall back and NEVER leak private detail.
  for (const [reply, pattern] of [
    [{isError: true, structuredContent: {statusCode: 403, message: 'private detail'}}, /HTTP 403/],
    [{isError: true, content: [{type: 'text', text: 'HTTP 403'}]}, /HTTP 403/],
    [{isError: true, structuredContent: {statusCode: 404, message: 'private detail'}}, /Resource not found/],
    [{isError: true, structuredContent: {statusCode: 409, message: 'private detail'}}, /conflict/i],
    [{isError: true, structuredContent: {statusCode: 429, message: 'private detail'}}, /capacity/i],
    [{isError: true, content: [{type: 'text', text: 'HTTP 429'}]}, /capacity/i],
    [{isError: true, structuredContent: {error: {code: 'upload_capacity', message: 'private detail'}}}, /capacity/i],
    [{isError: true, structuredContent: {code: 'upload_not_found', statusCode: 404, message: 'private detail'}}, /expired/i],
  ]) {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          ops.push(tool === 'write_api_endpoint' ? input.operationId : tool)
          return reply
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, pattern)
    assert.doesNotMatch(res.deny, /private detail/)
    assert.deepEqual(ops, ['createFileUpload'])
    assert.deepEqual(procHost.spawned.map(s => s.op), ['check-source'])
  }

  // 6. Failure after first chunk (including 501 on chunk 2) cancels and NEVER falls back.
  for (const secondChunkReply of [
    {isError: true, structuredContent: {statusCode: 501, error: {code: 'file_upload_chunks_unavailable'}}},
    {isError: true, structuredContent: {statusCode: 409}},
    {isError: true, structuredContent: {statusCode: 500}},
  ]) {
    const ops = []
    let appendCount = 0
    let offset = 0
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') {
            return {isError: false, structuredContent: {upload_id: 'up-mid', chunk_size_bytes: 4096}}
          }
          if (op === 'appendFileUploadChunk') {
            appendCount += 1
            if (appendCount === 1) {
              offset += Buffer.from(input.arguments.body_base64, 'base64').length
              return {isError: false, structuredContent: {upload_offset: offset}}
            }
            return secondChunkReply
          }
          if (op === 'cancelFileUpload') {
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected op after chunk 1: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.ok(res.deny)
    assert.deepEqual(ops, ['createFileUpload', 'appendFileUploadChunk', 'appendFileUploadChunk', 'cancelFileUpload'])
    assert.ok(procHost.spawned.every(s => s.returned))
  }

  // 7. Invalid chunk_size_bytes cancels session; completeFileUpload failure does NOT cancel.
  for (const badSize of [0, -1, 1.5, true, '1024']) {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') {
            return {isError: false, structuredContent: {upload_id: 'up-bad-sz', chunk_size_bytes: badSize}}
          }
          if (op === 'cancelFileUpload') {
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected op: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, /chunk_size_bytes/)
    assert.deepEqual(ops, ['createFileUpload', 'cancelFileUpload'])
  }

  for (const completeReply of [
    {isError: true, content: [{type: 'text', text: 'HTTP 500'}]},
    {isError: false, content: [{type: 'text', text: 'HTTP 202'}]},
  ]) {
    const ops = []
    let offset = 0
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') {
            return {isError: false, structuredContent: {upload_id: 'up-comp'}}
          }
          if (op === 'appendFileUploadChunk') {
            offset += Buffer.from(input.arguments.body_base64, 'base64').length
            return {isError: false, structuredContent: {upload_offset: offset}}
          }
          if (op === 'completeFileUpload') return completeReply
          throw new Error('Unexpected op on complete failure: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.ok(res.deny)
    assert.deepEqual(ops, ['createFileUpload', 'appendFileUploadChunk', 'completeFileUpload'])
  }

  // 8. check-source failure rejects missing source before any MCP call.
  {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          ops.push(tool === 'write_api_endpoint' ? input.operationId : tool)
          return {}
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: join(workDir, 'does-not-exist'),
      remote_destination: '/workspace/missing',
    })
    assert.ok(res.deny)
    assert.deepEqual(ops, [])
  }

  // 9. Worker mid-stream exit code 2, truncated frame, and malformed frames cancel and clean up.
  for (const [label, events, expectedPattern] of [
    [
      'worker-toctou',
      [
        {done: false, value: {stream: 'stdout', text: '4 QUFB'}},
        {done: false, value: {stream: 'stderr', text: 'Source changed while being read\n'}},
        {done: true, value: {code: 2}},
      ],
      /Source changed while being read/,
    ],
    [
      'truncated-frame',
      [
        {done: false, value: {stream: 'stdout', text: '4 QUFB'}},
        {done: true, value: {code: 0}},
      ],
      /truncated chunk frame/,
    ],
    [
      'malformed-frame',
      [
        {done: false, value: {stream: 'stdout', text: 'not-a-valid-frame\n'}},
        {done: true, value: {code: 0}},
      ],
      /malformed chunk frame/,
    ],
    [
      'oversized-len',
      [
        {done: false, value: {stream: 'stdout', text: '9999999 QUFB\n'}},
        {done: true, value: {code: 0}},
      ],
      /malformed chunk length/,
    ],
  ]) {
    const ops = []
    const procHost = createProcessHost({
      overridePackChunks(record) {
        let i = 0
        return {
          async next() {
            return events[i++] ?? {done: true, value: {code: 0}}
          },
          async return() {
            record.returned = true
            return {done: true, value: undefined}
          },
        }
      },
    })
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') {
            return {isError: false, structuredContent: {upload_id: 'up-worker', chunk_size_bytes: 4096}}
          }
          if (op === 'cancelFileUpload') {
            return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          }
          throw new Error('Unexpected op in ' + label + ': ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, expectedPattern, label)
    assert.deepEqual(ops, ['createFileUpload', 'cancelFileUpload'])
    assert.ok(procHost.spawned.every(s => s.returned), label + ' must return child process')
  }

  // 10. Prototype-chain / non-string error codes, invalid upload_id, zero-byte worker, and return() error preservation.
  for (const weirdCode of ['toString', 'constructor', '__proto__', ['unexpected']]) {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          ops.push(tool === 'write_api_endpoint' ? input.operationId : tool)
          return {isError: true, structuredContent: {error: {code: weirdCode, message: 'private detail'}}}
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, /completion is unknown/)
    assert.doesNotMatch(res.deny, /private detail/)
    assert.deepEqual(ops, ['createFileUpload'])
  }

  for (const badUploadId of [undefined, '', 123]) {
    const ops = []
    const procHost = createProcessHost()
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          ops.push(tool === 'write_api_endpoint' ? input.operationId : tool)
          return {isError: false, structuredContent: {upload_id: badUploadId}}
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, /invalid upload_id/)
    assert.deepEqual(ops, ['createFileUpload'])
  }

  {
    const ops = []
    const procHost = createProcessHost({
      overridePackChunks(record) {
        return {
          async next() {
            return {done: true, value: {code: 0}}
          },
          async return() {
            record.returned = true
            return {done: true, value: undefined}
          },
        }
      },
    })
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') return {isError: false, structuredContent: {upload_id: 'up-empty'}}
          if (op === 'cancelFileUpload') return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          throw new Error('Unexpected op: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, /no archive bytes/)
    assert.deepEqual(ops, ['createFileUpload', 'cancelFileUpload'])
    assert.ok(procHost.spawned.every(s => s.returned))
  }

  {
    const ops = []
    const procHost = createProcessHost({
      overridePackChunks(record) {
        let sent = false
        return {
          async next() {
            if (!sent) {
              sent = true
              return {done: false, value: {stream: 'stdout', text: '4 QUFBQQ==\n'}}
            }
            return {done: true, value: {code: 0}}
          },
          async return() {
            record.returned = true
            throw new Error('close failure must not mask primary error')
          },
        }
      },
    })
    const host = {
      plugin: {root: PLUGIN_ROOT},
      process: procHost,
      mcp: {
        async call(_conn, tool, input) {
          const op = tool === 'write_api_endpoint' ? input.operationId : tool
          ops.push(op)
          if (op === 'createFileUpload') return {isError: false, structuredContent: {upload_id: 'up-close'}}
          if (op === 'appendFileUploadChunk') return {isError: false, structuredContent: {upload_offset: 999}}
          if (op === 'cancelFileUpload') return {isError: false, content: [{type: 'text', text: 'HTTP 204'}]}
          throw new Error('Unexpected op: ' + op)
        },
      },
    }
    const res = await upload(host, {
      connection: 'conn-1',
      box_id: 'box-1',
      local_source: smallDir,
      remote_destination: '/workspace/small',
    })
    assert.match(res.deny, /upload_offset/)
    assert.deepEqual(ops, ['createFileUpload', 'appendFileUploadChunk', 'cancelFileUpload'])
    assert.ok(procHost.spawned.every(s => s.returned))
  }
} finally {
  rmSync(workDir, {recursive: true, force: true})
}
