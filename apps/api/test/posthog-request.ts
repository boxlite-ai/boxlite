/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { IncomingMessage } from 'node:http'
import { gunzipSync } from 'node:zlib'

/** Decode the actual bytes sent by posthog-node, including compressed capture v1 requests. */
export async function readPostHogRequest(request: IncomingMessage) {
  const chunks: Buffer[] = []
  for await (const chunk of request) chunks.push(chunk)
  const body = Buffer.concat(chunks)
  const payload = request.headers['content-encoding'] === 'gzip' ? gunzipSync(body) : body
  return JSON.parse(payload.toString())
}
