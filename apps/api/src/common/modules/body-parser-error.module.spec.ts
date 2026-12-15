/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { STATUS_CODES } from 'node:http'
import { BodyParserErrorModule, bodyParserException } from './body-parser-error.module'

describe('bodyParserException', () => {
  it.each([
    [400, 'entity.parse.failed', 'Unexpected token', 'invalid_argument', 'Invalid JSON in request body'],
    [413, 'entity.too.large', 'request entity too large', 'invalid_argument'],
    [400, undefined, 'Decompression failed', 'invalid_argument'],
    [415, 'encoding.unsupported', 'unsupported content encoding "zstd"', 'unsupported'],
    [415, 'charset.unsupported', 'unsupported charset "LATIN1"', 'unsupported'],
  ] as const)('maps %i %s', (status, type, detail, code, message: string = detail) => {
    const error = Object.assign(new Error(detail), { status }, type && { type })
    const exception = bodyParserException(error)
    expect(exception?.getStatus()).toBe(status)
    expect(exception?.getResponse()).toEqual({ statusCode: status, error: STATUS_CODES[status], message, code })
  })

  it('leaves what is not a parser refusal to the handler behind it', () => {
    expect(bodyParserException(new Error('connect ECONNREFUSED'))).toBeUndefined()
    expect(bodyParserException(Object.assign(new Error('boom'), { status: 500 }))).toBeUndefined()
    expect(bodyParserException('unsupported')).toBeUndefined()
  })

  it.each([
    ['/api/v1/boxes/box-1/agents/sessions', 415, 'encoding.unsupported'],
    ['/api/v1/boxes/box-1/agents/sessions', 400, undefined],
    ['/api/v1/organizations/org-1', 415, 'encoding.unsupported'],
    ['/api/v1/organizations/org-1', 400, 'entity.parse.failed'],
  ] as const)('passes %s (%i) through to next() for nested error envelopes', (path, status, type) => {
    let middleware!: (err: unknown, req: unknown, res: unknown, next: (e?: unknown) => void) => void
    const mod = new BodyParserErrorModule({
      httpAdapter: { getInstance: () => ({ use: (fn: typeof middleware) => (middleware = fn) }) },
    } as never)
    mod.onModuleInit()
    const err = Object.assign(new Error('parser failure'), { status }, type && { type })
    const res = { status: jest.fn().mockReturnThis(), json: jest.fn() }
    const next = jest.fn()
    middleware(err, { path, get: () => undefined }, res, next)
    expect(next).toHaveBeenCalledWith(err)
    expect(res.status).not.toHaveBeenCalled()
  })
})
