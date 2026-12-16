// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

const MAX_ERROR_BYTES = 64 * 1024

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

/** HTTP and WebSocket refusals share the Runner wire format and buffer limit. */
export class RunnerErrorBody {
  private readonly chunks: Buffer[] = []
  private size = 0

  /** False means the reader can immediately answer from the status alone. */
  append(chunk: Buffer | string): boolean {
    this.size += Buffer.byteLength(chunk)
    if (this.size > MAX_ERROR_BYTES) return false
    this.chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
    return true
  }

  parse() {
    let payload: Record<string, unknown> = {}
    if (this.size > 0 && this.size <= MAX_ERROR_BYTES) {
      try {
        const parsed: unknown = JSON.parse(Buffer.concat(this.chunks, this.size).toString())
        if (isRecord(parsed)) payload = parsed
      } catch {
        // A legacy Runner can return plain text. Use the status fallback.
      }
    }
    const envelope = isRecord(payload.error) ? payload.error : undefined
    const detail = envelope ?? payload
    const message = typeof detail.message === 'string' ? detail.message : undefined
    const legacy = typeof payload.error === 'string' ? payload.error : undefined
    return { payload, envelope, detail, message, legacy }
  }
}
