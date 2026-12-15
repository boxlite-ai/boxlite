/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpStatus, NotFoundException, RequestTimeoutException, UnauthorizedException } from '@nestjs/common'
import { ThrottlerException } from '@nestjs/throttler'
import { QueryFailedError } from 'typeorm'
import { httpFailureFixture as setup } from '../../test/http-failure'
import { RunnerApiError } from '../box/errors/runner-api-error'
import { BoxCreationAdmissionUnavailableError } from '../box/errors/box-creation-limit.error'
import { BoxPreparingImageTimeoutError } from '../box/errors/box-preparing-image-timeout.error'
import { BoxProgressPhase } from '../box/enums/box-progress-phase.enum'

describe('AllExceptionsFilter', () => {
  it('challenges missing or invalid credentials without replacing a route challenge', async () => {
    const api = setup()
    await api.filter.catch(new UnauthorizedException(), api.host)
    expect(api.status).toHaveBeenCalledWith(401)
    expect(api.setHeader).toHaveBeenCalledWith('WWW-Authenticate', 'Bearer')

    const mcp = setup('/api/mcp', 'Bearer realm="mcp"')
    await mcp.filter.catch(new UnauthorizedException(), mcp.host)
    expect(mcp.setHeader).not.toHaveBeenCalledWith('WWW-Authenticate', expect.anything())
  })

  it('keeps the Admin error envelope for unmapped statuses', async () => {
    const { filter, host, json } = setup('/api/v1/organizations')
    await filter.catch(new RequestTimeoutException('timeout'), host)
    expect(json).toHaveBeenCalledWith({ error: { type: 'InternalError', code: 'internal', message: 'timeout' } })
  })

  it('reports the failed-auth limit instead of a credential rejection', async () => {
    const { filter, host, incrementFailedAuth, status, json } = setup()
    incrementFailedAuth.mockRejectedValue(new ThrottlerException())
    await filter.catch(new UnauthorizedException(), host)
    expect(status).toHaveBeenCalledWith(429)
    expect(json).toHaveBeenCalledWith(expect.objectContaining({ code: 'resource_exhausted' }))
  })

  it.each(['box-1', undefined, '', 123, { id: 'box-1' }])('only forwards a valid timeout Box ID: %p', async (boxId) => {
    const { filter, host, json, status } = setup()

    await filter.catch(new RequestTimeoutException({ message: 'Startup is still pending', boxId }), host)

    expect(status).toHaveBeenCalledWith(HttpStatus.REQUEST_TIMEOUT)
    if (boxId === 'box-1') {
      expect(json).toHaveBeenCalledWith(expect.objectContaining({ boxId: 'box-1' }))
    } else {
      expect(json.mock.calls[0][0]).not.toHaveProperty('boxId')
    }
  })

  it.each([true, false, 'yes', undefined])('only forwards a boolean recoverable flag: %p', async (recoverable) => {
    const { filter, host, json } = setup()

    await filter.catch(new RequestTimeoutException({ message: 'Startup is still pending', recoverable }), host)

    if (typeof recoverable === 'boolean') {
      expect(json).toHaveBeenCalledWith(expect.objectContaining({ recoverable }))
    } else {
      expect(json.mock.calls[0][0]).not.toHaveProperty('recoverable')
    }
  })

  it.each([
    ['/.well-known/oauth-protected-resource/mcp', false],
    // Express routes ignore case, so this reaches the metadata route too.
    ['/.WELL-KNOWN/oauth-protected-resource/mcp', false],
    ['/boxes/some-client-route', true],
  ])('answers a missing %s with the dashboard: %p', async (path, dashboard) => {
    const { filter, host, status, sendFile } = setup(path)

    await filter.catch(new NotFoundException(), host)

    expect(sendFile).toHaveBeenCalledTimes(dashboard ? 1 : 0)
    if (!dashboard) expect(status).toHaveBeenCalledWith(HttpStatus.NOT_FOUND)
  })

  it('serializes HttpException code fields into the JSON response', async () => {
    const { filter, host, json, status } = setup()

    await filter.catch(
      new RunnerApiError('Runner API returned a non-JSON error response', 503, 'runner_non_json_error'),
      host,
    )

    expect(status).toHaveBeenCalledWith(HttpStatus.BAD_GATEWAY)
    expect(json).toHaveBeenCalledWith(
      expect.objectContaining({
        path: '/api/v1/org/boxes',
        statusCode: HttpStatus.BAD_GATEWAY,
        error: 'Bad Gateway',
        message: 'Runner API returned a non-JSON error response',
        code: 'upstream_unavailable',
      }),
    )
  })

  it('sets Retry-After for a temporarily contended creation admission', async () => {
    const { filter, host, status, setHeader } = setup()
    const exception = new BoxCreationAdmissionUnavailableError('Box creation admission remained contended', 5)

    await filter.catch(exception, host)

    expect(setHeader).toHaveBeenCalledWith('Retry-After', '5')
    expect(status).toHaveBeenCalledWith(HttpStatus.SERVICE_UNAVAILABLE)
  })

  /**
   * A timeout on a box still pulling its image says so in the body, in the
   * same shape the box's own representation uses. Everything else about the
   * response stays flat — the structured field is the exception, not the rule.
   */
  it('forwards a failure’s progress and derives its Retry-After', async () => {
    const { filter, host, json, status, setHeader } = setup('/api/v1/boxes')
    const exception = new BoxPreparingImageTimeoutError('Timed out waiting for box box-1 to reach started', {
      phase: BoxProgressPhase.PREPARING_IMAGE,
      retryAfterMs: 5000,
    })

    await filter.catch(exception, host)

    expect(status).toHaveBeenCalledWith(HttpStatus.REQUEST_TIMEOUT)
    expect(setHeader).toHaveBeenCalledWith('Retry-After', '5')
    expect(json).toHaveBeenCalledWith(
      expect.objectContaining({
        statusCode: HttpStatus.REQUEST_TIMEOUT,
        message: 'Timed out waiting for box box-1 to reach started',
        progress: { phase: BoxProgressPhase.PREPARING_IMAGE, retryAfterMs: 5000 },
      }),
    )
  })

  it('leaves the body flat when a failure carries no progress', async () => {
    const { filter, host, json } = setup('/api/v1/boxes')

    await filter.catch(new RequestTimeoutException('Timed out waiting for box box-1 to reach started'), host)

    expect(json).toHaveBeenCalledWith(expect.not.objectContaining({ progress: expect.anything() }))
  })

  const refused = Object.assign(new Error('connection refused'), { code: 'ECONNREFUSED' })
  it.each([
    [Object.assign(new Error('connection closed'), { code: '57P01' }), 'database_error'],
    [new QueryFailedError('select 1', [], refused), 'database_error'],
    [
      Object.assign(new Error('Redis retries exhausted'), { name: 'MaxRetriesPerRequestError' }),
      'upstream_unavailable',
    ],
    [refused, 'upstream_unavailable'],
  ] as const)('answers %s with 503 %s', async (failure, code) => {
    const { filter, host, json, status, setHeader, incrementFailedAuth } = setup()
    await filter.catch(failure, host)
    expect(incrementFailedAuth).not.toHaveBeenCalled()
    expect(status).toHaveBeenCalledWith(HttpStatus.SERVICE_UNAVAILABLE)
    expect(setHeader).toHaveBeenCalledWith('Retry-After', expect.stringMatching(/^[1-9]\d*$/))
    expect(json).toHaveBeenCalledWith(expect.objectContaining({ statusCode: HttpStatus.SERVICE_UNAVAILABLE, code }))
  })

  it('labels a failure it cannot classify as internal', async () => {
    const { filter, host, json, status, setHeader } = setup()

    await filter.catch(new TypeError('Cannot read properties of undefined'), host)

    expect(status).toHaveBeenCalledWith(HttpStatus.INTERNAL_SERVER_ERROR)
    expect(setHeader).not.toHaveBeenCalledWith('Retry-After', expect.anything())
    expect(json).toHaveBeenCalledWith(
      expect.objectContaining({ statusCode: HttpStatus.INTERNAL_SERVER_ERROR, code: 'internal' }),
    )
  })
})
