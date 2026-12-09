// Claude runs these handlers after the session authorizes the registered tool and its input.

const DEFAULT_CHUNK_SIZE = 1024 * 1024

class TransferError extends Error {}
class ChunkUploadUnavailableError extends TransferError {}

const ERROR_CODE_MESSAGES = {
  invalid_argument: 'Invalid transfer arguments. Check the remote path',
  invalid_state: 'Transfer unavailable in the current Box state. Check the Box status',
  box_stopped: 'Box is stopped; start the Box before uploading',
  upload_timeout: 'Upload timed out before completion; inspect the destination before retrying',
  upload_capacity: 'Server upload capacity reached; try again later',
  upload_offset_mismatch: 'Upload chunk offset mismatch; upload aborted',
  upload_not_found: 'Upload session not found or expired',
  file_upload_chunks_unavailable: 'Chunked file upload is unavailable on this server',
}

async function archive($, operation, path, input) {
  const worker = $.plugin.root + '/skills/boxlite/scripts/archive_worker.py'
  const process = $.process.spawn({argv: ['python3', '-E', '-s', '-B', worker, operation, path], input})
  const chunks = []
  let error = ''
  try {
    for (;;) {
      const event = await process.next()
      if (event.done) {
        if (event.value.code === 2) throw new TransferError(error.trim() || 'Archive operation failed')
        if (event.value.code !== 0) throw new TransferError('Archive worker failed')
        return chunks.join('')
      }
      const {stream, text} = event.value
      if (stream === 'stderr') {
        error = (error + text).slice(0, 512)
      } else {
        chunks.push(text)
      }
    }
  } finally {
    await process.return()
  }
}

function parseChunkLine(line, chunkSize) {
  const space = line.indexOf(' ')
  if (space <= 0 || line.indexOf(' ', space + 1) !== -1) {
    throw new TransferError('Archive worker returned malformed chunk frame')
  }
  const lenText = line.slice(0, space)
  if (!/^[1-9][0-9]*$/.test(lenText)) {
    throw new TransferError('Archive worker returned malformed chunk length')
  }
  const byteLen = Number(lenText)
  if (!Number.isSafeInteger(byteLen) || byteLen <= 0 || byteLen > chunkSize) {
    throw new TransferError('Archive worker returned malformed chunk length')
  }
  const bodyBase64 = line.slice(space + 1)
  if (!bodyBase64 || /\s/.test(bodyBase64)) {
    throw new TransferError('Archive worker returned malformed chunk payload')
  }
  return {byteLen, bodyBase64}
}

async function streamArchiveChunks($, path, chunkSize, onChunk) {
  const worker = $.plugin.root + '/skills/boxlite/scripts/archive_worker.py'
  const proc = $.process.spawn({
    argv: ['python3', '-E', '-s', '-B', worker, 'pack-chunks', path, String(chunkSize)],
  })
  let stdoutParts = []
  let error = ''
  let failed = false
  try {
    for (;;) {
      const event = await proc.next()
      if (event.done) {
        if (event.value.code === 2) throw new TransferError(error.trim() || 'Archive operation failed')
        if (event.value.code !== 0) throw new TransferError('Archive worker failed')
        if (stdoutParts.length > 0) throw new TransferError('Archive worker returned truncated chunk frame')
        return
      }
      const {stream, text} = event.value
      if (stream === 'stderr') {
        error = (error + text).slice(0, 512)
        continue
      }
      if (stream !== 'stdout' || !text) continue
      let start = 0
      let newline = text.indexOf('\n')
      while (newline !== -1) {
        const segment = text.slice(start, newline)
        const line = stdoutParts.length > 0 ? stdoutParts.join('') + segment : segment
        stdoutParts = []
        const {byteLen, bodyBase64} = parseChunkLine(line, chunkSize)
        await onChunk(byteLen, bodyBase64)
        start = newline + 1
        newline = text.indexOf('\n', start)
      }
      if (start < text.length) stdoutParts.push(text.slice(start))
    }
  } catch (err) {
    failed = true
    throw err
  } finally {
    try {
      await proc.return()
    } catch (closeErr) {
      if (!failed) throw closeErr
    }
  }
}

function extractErrorDetail(result) {
  const item = Array.isArray(result.content) && result.content.length === 1 ? result.content[0] : null
  const text = item?.type === 'text' && typeof item.text === 'string' ? item.text : ''
  let detail = result.structuredContent
  if (detail == null && text.trimStart().startsWith('{')) {
    try { detail = JSON.parse(text) } catch { /* Unrecognized server text uses the generic message. */ }
  }
  detail = detail && typeof detail === 'object' && !Array.isArray(detail) ? detail : {}
  const rawCode = detail.error && typeof detail.error === 'object' && !Array.isArray(detail.error)
    ? detail.error.code
    : detail.code
  const code = typeof rawCode === 'string' ? rawCode : null
  return {text, detail, code}
}

function isChunkUploadUnavailable(result) {
  if (!result || typeof result !== 'object') return false
  const {text, detail, code} = extractErrorDetail(result)
  if (detail.statusCode === 501 || text === 'HTTP 501') return true
  if (code === 'file_upload_chunks_unavailable') return true
  const trimmed = text.trim()
  return trimmed === 'Unknown operationId: createFileUpload' || trimmed === 'Unknown operation: createFileUpload'
}

function fileErrorMessage(tool, result) {
  const {text, detail, code} = extractErrorDetail(result)
  const statusCode = detail.statusCode
  if (statusCode === 403 || text === 'HTTP 403') {
    return tool === 'downloadFiles'
      ? 'Server refused the download (HTTP 403). Check connection permissions. BoxLite Cloud requires write:boxes'
      : 'Server refused the upload (HTTP 403). Check permissions for the selected connection'
  }
  if (text === 'Invalid value for path argument box_id') return 'Invalid Box ID. Check the selected Box ID'
  if (code && Object.hasOwn(ERROR_CODE_MESSAGES, code)) return ERROR_CODE_MESSAGES[code]
  if (code === 'not_found' || statusCode === 404 || text === 'HTTP 404') {
    return 'Resource not found. Check the Box ID and remote path'
  }
  if (statusCode === 429 || text === 'HTTP 429') return ERROR_CODE_MESSAGES.upload_capacity
  if (statusCode === 501 || text === 'HTTP 501') return ERROR_CODE_MESSAGES.file_upload_chunks_unavailable
  if (statusCode === 409 || text === 'HTTP 409') return 'Upload conflict; check the destination path or upload state'
  if (statusCode === 413 || text === 'HTTP 413') return 'Upload chunk exceeds the server size limit'
  if (statusCode === 415 || text === 'HTTP 415') return 'Server rejected the upload chunk media type'
  if (tool === 'downloadFiles' && /^(?:GET \/\S+ returned more than 8388608 bytes|Response of [0-9]+ bytes exceeds the 8388608-byte limit)$/.test(text)) {
    return 'Download exceeds the 8 MiB limit. Select fewer or smaller files'
  }
  return tool + ' failed on the selected connection; completion is unknown'
}

function parseJsonResult(result, errorMessage) {
  let value = result.structuredContent
  if (value == null) {
    const content = result.content
    if (!Array.isArray(content) || content.length !== 1 || content[0]?.type !== 'text' || typeof content[0].text !== 'string') {
      throw new TransferError(errorMessage)
    }
    try {
      value = JSON.parse(content[0].text)
    } catch {
      throw new TransferError(errorMessage)
    }
  }
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new TransferError(errorMessage)
  }
  return value
}

function requireHttp204(result, operation) {
  const content = result.content
  if (!Array.isArray(content) || content.length !== 1 || content[0]?.type !== 'text' || content[0].text !== 'HTTP 204') {
    throw new TransferError(operation + ' returned no HTTP 204 acknowledgment; completion is unknown')
  }
}

async function callFileTool($, connection, tool, input) {
  let result
  try {
    result = await $.mcp.call(connection, tool, input)
  } catch {
    // Host exceptions can contain the raw request or response.
  }
  if (result && typeof result === 'object' && !Array.isArray(result) && !result.isError) return result
  if (result?.isError === true) {
    if (tool === 'write_api_endpoint' && isChunkUploadUnavailable(result)) {
      throw new ChunkUploadUnavailableError(fileErrorMessage(tool, result))
    }
    throw new TransferError(fileErrorMessage(tool, result))
  }
  throw new TransferError(tool + ' failed on the selected connection; completion is unknown')
}

function writeApi($, connection, operationId, apiArgs) {
  return callFileTool($, connection, 'write_api_endpoint', {operationId, arguments: apiArgs})
}

async function uploadLegacy($, args) {
  const body = await archive($, 'pack', args.local_source)
  const result = await callFileTool($, args.connection, 'uploadFiles', {
    box_id: args.box_id, path: args.remote_destination, body_base64: body,
  })
  requireHttp204(result, 'uploadFiles')
  return args.remote_destination
}

async function upload($, args) {
  await archive($, 'check-source', args.local_source)
  let sessionResult
  try {
    sessionResult = await writeApi($, args.connection, 'createFileUpload', {
      box_id: args.box_id,
      body: {path: args.remote_destination, overwrite: true},
    })
  } catch (error) {
    if (error instanceof ChunkUploadUnavailableError) {
      return uploadLegacy($, args)
    }
    throw error
  }

  const session = parseJsonResult(sessionResult, 'createFileUpload returned malformed session metadata')
  const uploadId = session.upload_id
  if (typeof uploadId !== 'string' || !uploadId) {
    throw new TransferError('createFileUpload returned an invalid upload_id')
  }

  let completing = false
  try {
    const rawChunkSize = session.chunk_size_bytes
    let chunkSize
    if (rawChunkSize == null) {
      chunkSize = DEFAULT_CHUNK_SIZE
    } else if (typeof rawChunkSize !== 'number' || !Number.isSafeInteger(rawChunkSize) || rawChunkSize <= 0) {
      throw new TransferError('createFileUpload returned an invalid chunk_size_bytes')
    } else {
      chunkSize = Math.min(rawChunkSize, DEFAULT_CHUNK_SIZE)
    }

    let offset = 0
    await streamArchiveChunks($, args.local_source, chunkSize, async (byteLen, bodyBase64) => {
      const appendResult = await writeApi($, args.connection, 'appendFileUploadChunk', {
        box_id: args.box_id,
        upload_id: uploadId,
        'Upload-Offset': offset,
        body_base64: bodyBase64,
      })
      const ack = parseJsonResult(appendResult, 'appendFileUploadChunk returned malformed offset acknowledgment')
      const nextOffset = ack.upload_offset
      const expectedOffset = offset + byteLen
      if (typeof nextOffset !== 'number' || !Number.isSafeInteger(nextOffset) || nextOffset !== expectedOffset) {
        throw new TransferError('appendFileUploadChunk returned an unexpected upload_offset; upload aborted')
      }
      offset = expectedOffset
    })
    if (offset === 0) {
      throw new TransferError('Archive worker produced no archive bytes')
    }

    completing = true
    const completeResult = await writeApi($, args.connection, 'completeFileUpload', {
      box_id: args.box_id,
      upload_id: uploadId,
      body: {total_bytes: offset},
    })
    requireHttp204(completeResult, 'completeFileUpload')
    return args.remote_destination
  } catch (error) {
    if (!completing) {
      try {
        await writeApi($, args.connection, 'cancelFileUpload', {
          box_id: args.box_id,
          upload_id: uploadId,
        })
      } catch {
        // Keep the primary upload failure when best-effort cancellation fails.
      }
    }
    throw error
  }
}

async function download($, args) {
  await archive($, 'check', args.local_destination)
  const started = Date.now()
  const result = await callFileTool($, args.connection, 'downloadFiles', {
    box_id: args.box_id, path: args.remote_source,
  })
  const finished = Date.now()
  let data = result.structuredContent
  if (data == null && result.content?.length === 1 && result.content[0]?.type === 'text') {
    const text = result.content[0].text
    const notice = /^Error: result \([\d,]+ characters(?: across [\d,]+ lines?)?\) exceeds maximum allowed tokens\. Output has been saved to ([^\n]+)\.\nFormat: (?:JSON|Plain text)/.exec(text)
    if (notice) {
      const {transcriptPath} = await $.session.info()
      const receipt = {transcriptPath, connection: args.connection, started, finished, path: notice[1]}
      await archive($, 'save-result', args.local_destination, JSON.stringify(receipt))
      return args.local_destination
    }
    try {
      data = JSON.parse(text)
    } catch {
      throw new TransferError('downloadFiles returned malformed archive metadata')
    }
  }
  if (typeof data?.base64 !== 'string') {
    throw new TransferError('downloadFiles returned no archive bytes')
  }
  await archive($, 'save', args.local_destination, data.base64)
  return args.local_destination
}

const operations = [
  {name: 'upload', paths: ['local_source', 'remote_destination'],
    description: 'Upload a local file or directory to a Box. Supply the selected MCP connection and absolute paths.'},
  {name: 'download', paths: ['remote_source', 'local_destination'],
    description: 'Download from a Box into a new local directory. Supply the selected MCP connection and absolute paths.'},
]

export function register(on) {
  on('session.start', async ($, event, next) => {
    for (const {name, paths, description} of operations) {
      const required = ['connection', 'box_id', ...paths]
      const properties = Object.fromEntries(required.map(key => [key, {type: 'string', minLength: 1}]))
      await $.tool.register({name, description, inputSchema: {type: 'object', properties, required, additionalProperties: false}})
    }
    return next(event)
  })
  for (const {name, paths} of operations) {
    on('tool.run', {tool: 'mcp__boxlite__' + name}, async ($, args) => {
      if (!paths.every(key => args[key]?.startsWith('/'))) return {deny: 'Use absolute transfer paths'}
      try {
        const destination = name === 'upload' ? await upload($, args) : await download($, args)
        return {result: JSON.stringify({operation: name, status: 'completed', box_id: args.box_id, destination})}
      } catch (error) {
        return {deny: error instanceof TransferError ? error.message : 'BoxLite transfer failed; completion is unknown'}
      }
    }).catch(() => ({deny: 'BoxLite transfer failed; completion is unknown'}))
  }
}
