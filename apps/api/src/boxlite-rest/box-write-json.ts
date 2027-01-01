/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { json, type RequestHandler } from 'express'
import { decode } from 'iconv-lite'
import { hasDuplicateMembers } from '../common/utils/json-members'

export function isOutboundPut(method: string, path: string): boolean {
  return method === 'PUT' && /^\/(?:api\/)?v1\/(?:[^/]+\/)?boxes\/[^/]+\/network\/outbound\/?$/i.test(path)
}

export function isBoxPolicyWrite(method: string, path: string): boolean {
  return isOutboundPut(method, path) || (method === 'POST' && /^\/(?:api\/)?v1\/(?:[^/]+\/)?boxes\/?$/i.test(path))
}

const parse = json({
  verify(_req, _res, buffer, charset) {
    if (hasDuplicateMembers(decode(buffer, charset))) throw new SyntaxError('Duplicate JSON member')
  },
})

export const parseBoxWrite: RequestHandler = (req, res, next) => {
  parse(req, res, (error?: { type?: string }) => {
    // The parser attaches the raw body to syntax and verification errors.
    if (error?.type === 'entity.verify.failed' || error?.type === 'entity.parse.failed') {
      res.status(400).json({ statusCode: 400, message: 'Invalid JSON in request body', error: 'Bad Request' })
      return
    }
    next(error)
  })
}
