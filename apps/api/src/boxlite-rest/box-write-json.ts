/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { json, type RequestHandler } from 'express'
import { decode } from 'iconv-lite'

export function isOutboundPut(method: string, path: string): boolean {
  return method === 'PUT' && /^\/(?:api\/)?v1\/(?:[^/]+\/)?boxes\/[^/]+\/network\/outbound\/?$/i.test(path)
}

export function isBoxPolicyWrite(method: string, path: string): boolean {
  return isOutboundPut(method, path) || (method === 'POST' && /^\/(?:api\/)?v1\/(?:[^/]+\/)?boxes\/?$/i.test(path))
}

// Express validates the JSON syntax. Check member names before its parser
// discards earlier values, including a proxy binding followed by null.
function checkMemberNames(text: string): void {
  const objects: Set<string>[] = []
  for (let i = 0; i < text.length; i++) {
    if (text[i] === '{') objects.push(new Set())
    if (text[i] === '}') objects.pop()
    if (text[i] !== '"') continue

    const start = i
    while (++i < text.length && text[i] !== '"') {
      if (text[i] === '\\') i++
    }
    let next = i + 1
    while (next < text.length && /\s/.test(text[next])) next++
    const names = objects.at(-1)
    if (!names || text[next] !== ':') continue
    const name: string = JSON.parse(text.slice(start, i + 1))
    if (names.has(name)) throw new SyntaxError('Duplicate JSON member')
    names.add(name)
  }
}

const parse = json({
  verify(_req, _res, buffer, charset) {
    checkMemberNames(decode(buffer, charset))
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
