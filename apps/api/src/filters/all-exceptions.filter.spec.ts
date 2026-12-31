/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpStatus, Logger, NotFoundException, RequestTimeoutException } from '@nestjs/common'
import pino from 'pino'
import { QueryFailedError } from 'typeorm'
import { httpFailureFixture as setup } from '../../test/http-failure'
import { RunnerApiError } from '../box/errors/runner-api-error'
import { BoxCreationAdmissionUnavailableError } from '../box/errors/box-creation-limit.error'
import { BoxPreparingImageTimeoutError } from '../box/errors/box-preparing-image-timeout.error'
import { BoxProgressPhase } from '../box/enums/box-progress-phase.enum'

describe('AllExceptionsFilter', () => {
  it('logs database diagnostics without the Runner credential', async () => {
    const { filter, host, status } = setup()
    const key = 'synthetic-runner-secret'
    const driver = Object.assign(new Error('query failed'), { code: '08006' })
    let log = ''
    const logger = pino({}, { write: (line) => (log += line) })
    const spy = jest.spyOn(Logger.prototype, 'error').mockImplementation((value) => logger.error(value))
    try {
      await filter.catch(new QueryFailedError('SELECT runner WHERE apiKey = $1', [key], driver), host)
      expect(status).toHaveBeenCalledWith(503)
      expect(log).toContain('08006')
      expect(log).not.toContain(key)
    } finally {
      spy.mockRestore()
    }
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

  it.each([
    ['/.well-known/oauth-protected-resource/mcp', false],
    // Express routes ignore case, so this reaches the metadata route too.
    ['/.WELL-KNOWN/oauth-protected-resource/mcp', false],
    ['/assets/Agent-DhTEUTBh.js', false],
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
})
