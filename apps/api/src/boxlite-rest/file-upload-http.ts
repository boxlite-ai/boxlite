/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadGatewayException, BadRequestException, HttpException } from '@nestjs/common'
import type { Request, Response } from 'express'
import { STATUS_CODES, type IncomingMessage } from 'node:http'

const UPLOAD_CHUNK_BYTES = 1024 * 1024
const CREATE_RESPONSE_BYTES = 4096
const UPLOAD_ROUTE = /^\/(?:api\/)?v1\/(?:[^/]+\/)?boxes\/[^/]+\/file-uploads(?:\/[^/]+(?:\/complete)?)?\/?$/i
export const UPLOAD_ID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/

export function isFileUploadRoute(path: string): boolean {
  return UPLOAD_ROUTE.test(path.split('?', 1)[0])
}

export function unavailableFileUpload(): HttpException {
  return new HttpException(
    { code: 'file_upload_chunks_unavailable', message: 'Chunked file upload is unavailable' },
    501,
  )
}

export function validateFileUploadChunk(req: Request): void {
  const headerCount = (name: string) =>
    req.rawHeaders.filter((header, index) => index % 2 === 0 && header.toLowerCase() === name).length
  const offset = req.headers['upload-offset']
  const size = req.headers['content-length']
  if (
    headerCount('upload-offset') !== 1 ||
    typeof offset !== 'string' ||
    !/^(0|[1-9]\d{0,19})$/.test(offset) ||
    BigInt(offset) > 0xffff_ffff_ffff_ffffn
  ) {
    throw new BadRequestException('A single decimal Upload-Offset is required')
  }
  if (headerCount('content-length') !== 1 || !size || !/^[1-9]\d*$/.test(size) || req.headers['transfer-encoding']) {
    throw new BadRequestException('A positive Content-Length is required')
  }
  if (Number(size) > UPLOAD_CHUNK_BYTES) throw new HttpException('Upload chunk too large', 413)

  const encoding = req.headers['content-encoding']
  if (
    headerCount('content-type') !== 1 ||
    headerCount('content-encoding') > 1 ||
    (encoding !== undefined && encoding.toLowerCase() !== 'identity') ||
    req.headers['content-type']?.split(';', 1)[0].trim().toLowerCase() !== 'application/octet-stream'
  ) {
    throw new HttpException('Expected an uncompressed binary chunk', 415)
  }
}

export async function respondToUploadCreation(upstream: IncomingMessage, res: Response, path: string): Promise<void> {
  const status = upstream.statusCode ?? 502
  const possibleOldRoute = status === 404 && upstream.headers['content-type']?.startsWith('text/plain')
  res.once('close', () => upstream.destroy())
  if (status === 401) {
    upstream.resume()
    const fallback = STATUS_CODES[502] ?? 'Bad Gateway'
    res.status(502).json({ error: fallback, message: fallback, code: 'upstream_unavailable' })
    return
  }
  if (status !== 201 && !possibleOldRoute) {
    for (const name of ['content-type', 'content-encoding', 'retry-after']) {
      const value = upstream.headers[name]
      if (value !== undefined) res.setHeader(name, value)
    }
    upstream.on('error', (error) => res.destroy(error))
    upstream.pipe(res.status(status))
    return
  }

  let size = 0
  const chunks: Buffer[] = []
  for await (const chunk of upstream) {
    size += chunk.length
    if (size > CREATE_RESPONSE_BYTES) throw new BadGatewayException('Runner returned an oversized upload response')
    chunks.push(chunk)
  }
  const body = Buffer.concat(chunks).toString('utf8')
  if (possibleOldRoute) {
    if (body === '404 page not found') throw unavailableFileUpload()
    res.status(status).type('text/plain').send(body)
    return
  }

  const { upload_id, chunk_size_bytes } = JSON.parse(body)
  if (
    typeof upload_id !== 'string' ||
    !UPLOAD_ID.test(upload_id) ||
    !Number.isSafeInteger(chunk_size_bytes) ||
    chunk_size_bytes < 1 ||
    chunk_size_bytes > UPLOAD_CHUNK_BYTES
  ) {
    throw new BadGatewayException('Runner returned an invalid upload session')
  }
  const upload_url = `${path}/${upload_id}`
  res.location(upload_url).status(201).json({ upload_id, chunk_size_bytes, upload_url })
}
