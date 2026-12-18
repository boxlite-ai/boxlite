/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerApiError } from './runner-api-error'
import { sanitizedNonJsonRunnerMessage } from '../runner-adapter/runnerAdapter.v0'

describe('RunnerApiError', () => {
  it.each([
    [503, 'runner_non_json_error', 502, 'upstream_unavailable', 'engine_unavailable'],
    [400, 'runner_non_json_error', 502, 'upstream_unavailable', 'engine_unavailable'],
    [409, 'runner_non_json_error', 502, 'upstream_unavailable', 'engine_unavailable'],
    [422, 'runner_non_json_error', 502, 'upstream_unavailable', 'engine_unavailable'],
    [429, 'runner_non_json_error', 502, 'upstream_unavailable', 'engine_unavailable'],
    [408, undefined, 408, 'timeout', undefined],
    [409, undefined, 409, 'invalid_state', 'invalid_state'],
    [429, undefined, 429, 'resource_exhausted', undefined],
    [400, 'BAD_REQUEST', 400, 'invalid_argument', 'invalid_argument'],
    [400, 'INVALID_REQUEST_BODY', 400, 'invalid_argument', 'invalid_argument'],
    [501, 'NOT_IMPLEMENTED', 501, 'unsupported', undefined],
    [501, 'unsupported', 501, 'unsupported', undefined],
    [422, 'unsupported_image', 422, 'unsupported_image', undefined],
    [500, 'unsupported_code', 502, 'upstream_unavailable', 'engine_unavailable'],
    [500, undefined, 500, 'internal', 'internal'],
    [503, undefined, 503, 'upstream_unavailable', 'engine_unavailable'],
    [404, 'not_found', 502, 'upstream_unavailable', 'engine_unavailable'],
    [401, 'unauthenticated', 502, 'upstream_unavailable', 'internal'],
    [403, 'permission_denied', 502, 'upstream_unavailable', 'internal'],
  ] as const)('keeps Runner %i %s for cleanup and returns %i %s', (runnerStatus, reported, status, code, cause) => {
    const error = new RunnerApiError('Runner refused', runnerStatus, reported)
    expect(error.getStatus()).toBe(status)
    expect(error.getResponse()).toEqual({ statusCode: status, message: 'Runner refused', code })
    expect(error.runnerStatusCode).toBe(runnerStatus)
    expect(error.statusCode).toBe(runnerStatus)
    expect(error.failureCode).toBe(cause)
  })

  it('embeds a sanitized non-JSON runner response excerpt', () => {
    const message = sanitizedNonJsonRunnerMessage(`
      <html>
        <head><style>.hidden { display: none }</style></head>
        <body>
          <h1>502 Bad Gateway</h1>
          <script >window.secret = "do-not-include"</script >
          upstream connect error or disconnect/reset before headers. token=secret-value
        </body>
      </html>
    `)

    expect(message).toContain('502 Bad Gateway')
    expect(message).toContain('upstream connect error')
    expect(message).toContain('token=[redacted]')
    expect(message).not.toContain('<html>')
    expect(message).not.toContain('do-not-include')
  })
})
