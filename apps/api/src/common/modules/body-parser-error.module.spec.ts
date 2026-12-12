/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { STATUS_CODES } from 'node:http'
import { bodyParserException } from './body-parser-error.module'

// What body-parser raises: an error carrying its status and, for some, its type.
function refusal(status: number, message: string, type?: string): Error {
  return Object.assign(new Error(message), { status, ...(type ? { type } : {}) })
}

describe('bodyParserException', () => {
  it.each([
    [
      'a body that is not JSON',
      refusal(400, 'Unexpected token', 'entity.parse.failed'),
      400,
      'invalid_argument',
      'Invalid JSON in request body',
    ],
    [
      'a body over the limit',
      refusal(413, 'request entity too large', 'entity.too.large'),
      413,
      'invalid_argument',
      'request entity too large',
    ],
    [
      'a body whose decompression fails',
      refusal(400, 'Decompression failed'),
      400,
      'invalid_argument',
      'Decompression failed',
    ],
    [
      'an encoding the parser cannot take',
      refusal(415, 'unsupported content encoding "zstd"', 'encoding.unsupported'),
      415,
      'unsupported',
      'unsupported content encoding "zstd"',
    ],
    [
      'a charset the parser cannot take',
      refusal(415, 'unsupported charset "LATIN1"', 'charset.unsupported'),
      415,
      'unsupported',
      'unsupported charset "LATIN1"',
    ],
  ])('answers %s with its status and its code', (_, error, status, code, message) => {
    const exception = bodyParserException(error)!

    expect(exception.getStatus()).toBe(status)
    expect(exception.getResponse()).toEqual({ statusCode: status, error: STATUS_CODES[status], message, code })
  })

  it('leaves what is not a parser refusal to the handler behind it', () => {
    expect(bodyParserException(new Error('connect ECONNREFUSED'))).toBeUndefined()
    expect(bodyParserException(refusal(500, 'boom'))).toBeUndefined()
    expect(bodyParserException('unsupported')).toBeUndefined()
  })
})
