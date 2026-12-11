/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ArgumentsHost, HttpStatus, NotFoundException, RequestTimeoutException } from '@nestjs/common'
import { QueryFailedError } from 'typeorm'
import { AllExceptionsFilter } from './all-exceptions.filter'
import { RunnerApiError } from '../box/errors/runner-api-error'
import { BoxCreationAdmissionUnavailableError } from '../box/errors/box-creation-limit.error'
import { BoxPreparingImageTimeoutError } from '../box/errors/box-preparing-image-timeout.error'
import { BoxProgressPhase } from '../box/enums/box-progress-phase.enum'

describe('AllExceptionsFilter', () => {
  it.each(['box-1', undefined, '', 123, { id: 'box-1' }])('only forwards a valid timeout Box ID: %p', async (boxId) => {
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ status }),
        getRequest: () => ({ path: '/api/v1/org/boxes', url: '/api/v1/org/boxes' }),
      }),
    } as ArgumentsHost

    await filter.catch(new RequestTimeoutException({ message: 'Startup is still pending', boxId }), host)

    expect(status).toHaveBeenCalledWith(HttpStatus.REQUEST_TIMEOUT)
    if (boxId === 'box-1') {
      expect(json).toHaveBeenCalledWith(expect.objectContaining({ boxId: 'box-1' }))
    } else {
      expect(json.mock.calls[0][0]).not.toHaveProperty('boxId')
    }
  })

  it.each([true, false, 'yes', undefined])('only forwards a boolean recoverable flag: %p', async (recoverable) => {
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ status }),
        getRequest: () => ({ path: '/api/v1/org/boxes', url: '/api/v1/org/boxes' }),
      }),
    } as ArgumentsHost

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
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const sendFile = jest.fn()
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ status, sendFile }),
        getRequest: () => ({ path, url: path }),
      }),
    } as ArgumentsHost

    await filter.catch(new NotFoundException(), host)

    expect(sendFile).toHaveBeenCalledTimes(dashboard ? 1 : 0)
    if (!dashboard) expect(status).toHaveBeenCalledWith(HttpStatus.NOT_FOUND)
  })

  it('serializes HttpException code fields into the JSON response', async () => {
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ status }),
        getRequest: () => ({ path: '/api/v1/org/boxes', url: '/api/v1/org/boxes' }),
      }),
    } as ArgumentsHost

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
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const setHeader = jest.fn()
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ setHeader, status }),
        getRequest: () => ({ path: '/api/v1/org/boxes', url: '/api/v1/org/boxes' }),
      }),
    } as ArgumentsHost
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
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const setHeader = jest.fn()
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ setHeader, status }),
        getRequest: () => ({ path: '/api/v1/boxes', url: '/api/v1/boxes' }),
      }),
    } as ArgumentsHost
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
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ status }),
        getRequest: () => ({ path: '/api/v1/boxes', url: '/api/v1/boxes' }),
      }),
    } as ArgumentsHost

    await filter.catch(new RequestTimeoutException('Timed out waiting for box box-1 to reach started'), host)

    expect(json).toHaveBeenCalledWith(expect.not.objectContaining({ progress: expect.anything() }))
  })

  /**
   * A dependency the request needed being down is an outage with a name, not a
   * defect: the caller can retry, and 500 stays a count of bugs. Postgres names
   * a lost connection and exhausted resources by SQLSTATE or by the socket code
   * it failed on; the cache gives up after its retries per request.
   */
  it.each([
    [
      '[R016] a Postgres connection the server closed',
      new QueryFailedError('select 1', [], Object.assign(new Error('server closed the connection'), { code: '57P01' })),
      'database_error',
    ],
    [
      '[R016] a Postgres that refuses connections',
      new QueryFailedError('select 1', [], Object.assign(new Error('connect ECONNREFUSED'), { code: 'ECONNREFUSED' })),
      'database_error',
    ],
    [
      '[R176] a connection the Postgres pool failed to make',
      Object.assign(new Error('connect ECONNREFUSED 127.0.0.1:5432'), { code: 'ECONNREFUSED', dependency: 'postgres' }),
      'database_error',
    ],
    [
      '[R017] a cache that exhausted its retries per request',
      Object.assign(new Error('Reached the max retries per request limit'), { name: 'MaxRetriesPerRequestError' }),
      'upstream_unavailable',
    ],
    [
      '[R176] a socket outage without a driver attribution',
      Object.assign(new Error('connection refused'), { code: 'ECONNREFUSED' }),
      'upstream_unavailable',
    ],
  ])('answers %s with 503 and its code', async (_, failure, code) => {
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const setHeader = jest.fn()
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ setHeader, status }),
        getRequest: () => ({ path: '/api/v1/org/boxes', url: '/api/v1/org/boxes' }),
      }),
    } as ArgumentsHost

    await filter.catch(failure, host)

    expect(status).toHaveBeenCalledWith(HttpStatus.SERVICE_UNAVAILABLE)
    expect(setHeader).toHaveBeenCalledWith('Retry-After', expect.stringMatching(/^[1-9]\d*$/))
    expect(json).toHaveBeenCalledWith(expect.objectContaining({ statusCode: HttpStatus.SERVICE_UNAVAILABLE, code }))
  })

  it('[R018] [R078] [R139] [R151] [R157] [R166] labels a failure it cannot classify as internal', async () => {
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const setHeader = jest.fn()
    const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
    const host = {
      switchToHttp: () => ({
        getResponse: () => ({ setHeader, status }),
        getRequest: () => ({ path: '/api/v1/org/boxes', url: '/api/v1/org/boxes' }),
      }),
    } as ArgumentsHost

    await filter.catch(new TypeError('Cannot read properties of undefined'), host)

    expect(status).toHaveBeenCalledWith(HttpStatus.INTERNAL_SERVER_ERROR)
    expect(setHeader).not.toHaveBeenCalledWith('Retry-After', expect.anything())
    expect(json).toHaveBeenCalledWith(
      expect.objectContaining({ statusCode: HttpStatus.INTERNAL_SERVER_ERROR, code: 'internal' }),
    )
  })
})
