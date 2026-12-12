/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitter } from 'events'
import { setImmediate as nextTurn } from 'node:timers/promises'
import { HttpStatus, NotFoundException, RequestTimeoutException } from '@nestjs/common'
import { BoxProgressPhase } from '../enums/box-progress-phase.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxService } from './box.service'
import { BoxStateWaiterService } from './box-state-waiter.service'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { NotificationService } from '../../notification/services/notification.service'
import { BoxDesiredState } from '../enums/box-desired-state.enum'

function makeWaiter(initialState = BoxState.STARTING, toBoxDto?: (box: any) => Promise<any>) {
  const subscriber = new EventEmitter() as any
  subscriber.status = 'ready'
  subscriber.subscribe = jest.fn().mockResolvedValue(1)
  subscriber.quit = jest.fn().mockResolvedValue(undefined)
  const redis = { duplicate: jest.fn(() => subscriber) } as any
  const boxService = {
    findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-1', state: initialState }),
    toBoxDto: jest.fn(toBoxDto ?? (async (box: any) => box)),
    // The real refusal for a failed Box; the job of a failed deletion reads FAILED.
    readinessError: (box: any, message?: string) =>
      Object.assign(Object.create(BoxService.prototype), {
        jobRepository: { findOne: async () => ({ status: 'FAILED' }) },
      }).readinessError(box, message),
  } as any
  return { waiter: new BoxStateWaiterService(boxService, redis), subscriber, boxService, redis }
}

describe('BoxStateWaiterService', () => {
  it('keeps the post-subscription gap check cached and defers the fresh read', async () => {
    jest.useFakeTimers()
    const { waiter, boxService, subscriber } = makeWaiter()
    const pending = waiter.waitForStarted('box-1', 'org-1', 30).catch((error) => error)
    await jest.advanceTimersByTimeAsync(0)

    expect(boxService.findOneByIdOrName.mock.calls[1]).toEqual(['box-1', 'org-1'])

    await jest.advanceTimersByTimeAsync(2000)
    expect(boxService.findOneByIdOrName.mock.calls[2]).toEqual(['box-1', 'org-1', undefined, undefined, false])

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await pending
    jest.useRealTimers()
  })

  it('keeps the immediate ready path on the initial cached read', async () => {
    const { waiter, boxService } = makeWaiter(BoxState.STARTED)

    await waiter.waitForStarted('box-1', 'org-1', 5)

    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    expect(boxService.findOneByIdOrName.mock.calls[0][4]).not.toBe(false)
  })

  it('aborts a pending wait and removes its callback and timer', async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    const controller = new AbortController()
    const pending = waiter
      .waitForStarted('box-1', 'org-1', 30, undefined, undefined, controller.signal)
      .catch((error) => error)
    await jest.advanceTimersByTimeAsync(0)

    expect((waiter as any).callbacks.get('box-1')?.size).toBe(1)
    controller.abort()

    expect((await pending).name).toBe('AbortError')
    expect((waiter as any).callbacks.has('box-1')).toBe(false)

    await jest.advanceTimersByTimeAsync(2000)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(2)
    jest.useRealTimers()
  })

  it('fails the wait when the deferred fresh read uncovers a failed box', async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    const pending = waiter.waitForStarted('box-1', 'org-1', 30).catch((error) => error)
    await jest.advanceTimersByTimeAsync(0)

    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-1',
      state: BoxState.ERROR,
      errorReason: 'image pull denied',
    })
    await jest.advanceTimersByTimeAsync(2000)

    const error = await pending
    expect(error).toBeInstanceOf(BoxReadinessError)
    expect(error.getResponse()).toMatchObject({ code: 'internal' })
    jest.useRealTimers()
  })

  it('recovers a stale cache with one fresh read after the grace period', async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    const pending = waiter.waitForStarted('box-1', 'org-1', 30).catch((error) => error)
    await jest.advanceTimersByTimeAsync(0)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(2)

    boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-1', state: BoxState.STARTED })
    await jest.advanceTimersByTimeAsync(2000)

    expect(await pending).toEqual({ id: 'box-1', state: BoxState.STARTED })
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(3)
    jest.useRealTimers()
  })

  /**
   * A cache read can hang forever (connected-but-silent Redis behind the
   * TypeORM query cache). The fresh read is armed independently of that read's
   * settlement, and the timeout's diagnostic read races its own deadline, so
   * the wait still ends at — not after — its timeout.
   */
  it('still settles at the timeout when the post-subscribe cache read hangs', async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    boxService.findOneByIdOrName.mockImplementation(
      (
        _id: string,
        _organizationId: string,
        _returnDestroyed?: unknown,
        _lockTimeoutMs?: unknown,
        cacheOff?: boolean,
      ) =>
        cacheOff === false ? Promise.resolve({ id: 'box-1', state: BoxState.STARTING }) : new Promise(() => undefined),
    )
    const pending = waiter
      .waitForStarted('box-1', 'org-1', 30, undefined, { id: 'box-1', state: BoxState.CREATING })
      .catch((error) => error)

    await jest.advanceTimersByTimeAsync(0)
    await jest.advanceTimersByTimeAsync(2000)
    // The fresh read fires even though the cache read never settled.
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('box-1', 'org-1', undefined, undefined, false)

    await jest.advanceTimersByTimeAsync(30_000)
    await jest.advanceTimersByTimeAsync(2_000)

    const error = await pending
    expect(error).toBeInstanceOf(RequestTimeoutException)
    expect(error.getResponse()).toMatchObject({ boxId: 'box-1' })
    jest.useRealTimers()
  })

  it('resolves concurrent waiters for the same box from one state event', async () => {
    const { waiter, subscriber } = makeWaiter()
    const first = waiter.waitForStarted('box-1', 'org-1', 5)
    const second = waiter.waitForStarted('box-1', 'org-1', 5)
    await new Promise((resolve) => setImmediate(resolve))

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))

    await expect(Promise.all([first, second])).resolves.toEqual([
      { id: 'box-1', state: BoxState.STARTED },
      { id: 'box-1', state: BoxState.STARTED },
    ])
  })

  it('reuses the create snapshot and skips the fresh read when the event settles first', async () => {
    jest.useFakeTimers()
    const { waiter, subscriber, boxService } = makeWaiter()
    const initial = { id: 'box-1', state: BoxState.CREATING }
    const pending = waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial)
    await jest.advanceTimersByTimeAsync(0)

    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('box-1', 'org-1')

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await expect(pending).resolves.toEqual({ id: 'box-1', state: BoxState.STARTED })
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    jest.useRealTimers()
  })

  it('serves a create snapshot that already sits at the target through the fresh read', async () => {
    const fresh = { id: 'box-1', state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED }
    const { waiter, subscriber, boxService } = makeWaiter()
    boxService.findOneByIdOrName.mockResolvedValue(fresh)
    const onReached = jest.fn()

    const box = await waiter.waitForStarted('box-1', 'org-1', 30, onReached, {
      id: 'box-1',
      state: BoxState.STARTED,
    })

    expect(box).toBe(fresh)
    expect(onReached).toHaveBeenCalledTimes(1)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    expect(subscriber.subscribe).not.toHaveBeenCalled()
  })

  // A request for a Box that failed is answered by the cause recorded with
  // the failure, not by the fact that it failed.
  const failedBoxes: {
    name: string
    failureCode: string | null | undefined
    code: string
    status: number
    errorReason?: string
    recoverable?: boolean
  }[] = [
    {
      name: '[R158] a platform job that died',
      failureCode: 'engine_unavailable',
      code: 'engine_unavailable',
      status: 503,
    },
    {
      name: '[R007] an image that will not pull',
      failureCode: 'image_pull_failed',
      code: 'image_pull_failed',
      status: 422,
    },
    {
      name: '[R012] a disk the caller filled',
      failureCode: 'resource_exhausted',
      code: 'resource_exhausted',
      status: 429,
    },
    {
      name: '[R015] a state the caller must resolve',
      failureCode: 'invalid_state',
      code: 'invalid_state',
      status: 409,
    },
    { name: 'a cause nothing recorded', failureCode: undefined, code: 'internal', status: 500 },
    { name: 'a cause outside the vocabulary', failureCode: 'RUNNER_API_ERROR', code: 'internal', status: 500 },
    {
      name: 'an image pull failure recorded before its cause was kept',
      failureCode: null,
      errorReason:
        "Failed to pull image 'docker.io/library/alpine:latest': registry-1.docker.io has no such image (MANIFEST_UNKNOWN). Check the repository and the tag.",
      code: 'image_pull_failed',
      status: 422,
    },
    {
      name: 'a recoverable failure recorded before its cause was kept',
      failureCode: null,
      recoverable: true,
      code: 'resource_exhausted',
      status: 429,
    },
  ]
  it.each(failedBoxes)(
    'answers a failed Box as $name',
    async ({ failureCode, code, status, errorReason, recoverable }) => {
      const { waiter, boxService } = makeWaiter(BoxState.ERROR)
      const reason = errorReason ?? 'runner has not declared filestore'
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-1',
        state: BoxState.ERROR,
        errorReason: reason,
        failureCode,
        recoverable,
      })

      const error = await waiter.waitForStarted('box-1', 'org-1', 1).catch((failure) => failure)

      expect(error).toBeInstanceOf(BoxReadinessError)
      expect(error.getStatus()).toBe(status)
      expect(error.getResponse()).toMatchObject({
        message: `Box state transition failed: ${reason}`,
        code,
        recoverable: recoverable === true,
        boxId: 'box-1',
      })
    },
  )

  it.each([
    { row: '[R001] start', failureCode: 'engine_unavailable', status: 503, code: 'engine_unavailable' },
    { row: '[R020] auto-resume', failureCode: 'engine_unavailable', status: 503, code: 'engine_unavailable' },
    {
      row: '[R055] failed deletion',
      failureCode: 'engine_unavailable',
      status: 503,
      code: 'engine_unavailable',
      jobStatus: 'FAILED',
    },
    { row: '[R056] exec auto-resume', failureCode: null, status: 500, code: 'internal' },
    { row: '[R123] create', failureCode: 'engine_unavailable', status: 503, code: 'engine_unavailable' },
    { row: '[R125] image pull', failureCode: 'image_pull_failed', status: 422, code: 'image_pull_failed' },
  ])('answers a Box failure event during $row by cause', async ({ row, failureCode, status, code, jobStatus }) => {
    const { waiter, subscriber } = makeWaiter()
    const pending = expect(waiter.waitForStarted('box-1', 'org-1', 1)).rejects.toMatchObject({
      status,
      response: { code, boxId: 'box-1', ...(jobStatus && { jobStatus }) },
    })
    await nextTurn()

    const desiredState = row.startsWith('[R055]') ? BoxDesiredState.DESTROYED : BoxDesiredState.STARTED
    subscriber.emit(
      'message',
      BOX_EVENT_CHANNEL,
      JSON.stringify({ box: { id: 'box-1', state: BoxState.ERROR, desiredState, failureCode } }),
    )
    await pending
  })

  it('uses the event updatedAt for the final DTO activity', async () => {
    const { waiter, subscriber, boxService } = makeWaiter()
    const waiting = waiter.waitForStarted('box-1', 'org-1', 5)
    await new Promise((resolve) => setImmediate(resolve))
    const updatedAt = '2026-12-05T00:00:00.000Z'

    subscriber.emit(
      'message',
      BOX_EVENT_CHANNEL,
      JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED, updatedAt } }),
    )
    await waiting

    expect(boxService.toBoxDto).toHaveBeenCalledWith(expect.objectContaining({ id: 'box-1' }), {
      lastActivityAt: new Date(updatedAt),
    })
  })

  it('[R001] reads the recorded cause when the initial ERROR came from a DTO', async () => {
    const { waiter, boxService } = makeWaiter(BoxState.ERROR)
    const snapshot = { id: 'box-1', state: BoxState.ERROR }
    boxService.findOneByIdOrName.mockResolvedValue({ ...snapshot, failureCode: 'engine_unavailable' })

    await expect(waiter.waitForStarted('box-1', 'org-1', 1, undefined, snapshot)).rejects.toMatchObject({
      status: 503,
      response: { code: 'engine_unavailable', boxId: 'box-1' },
    })
  })

  it.each([
    { row: '[R010] start', state: BoxState.DESTROYING, desiredState: BoxDesiredState.DESTROYED },
    { row: '[R036] resume', state: BoxState.STOPPED, desiredState: BoxDesiredState.DESTROYED },
    { row: '[R067] exec', state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED },
    { row: '[R089] attach', state: BoxState.DESTROYED, desiredState: BoxDesiredState.DESTROYED },
    { row: '[R127] create', state: BoxState.STARTED, desiredState: BoxDesiredState.STOPPED },
  ])('answers a concurrent stop or deletion during $row', async ({ state, desiredState }) => {
    const { waiter, subscriber } = makeWaiter()
    const destroyed = state === BoxState.DESTROYED
    const pending = expect(waiter.waitForStarted('box-1', 'org-1', 1)).rejects.toMatchObject({
      status: destroyed ? 404 : 409,
      response: { code: destroyed ? 'not_found' : 'invalid_state' },
    })
    await nextTurn()

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state, desiredState } }))
    await pending
  })

  it('[R014] reports an accepted start whose Box row disappeared', async () => {
    const { waiter, boxService } = makeWaiter()
    boxService.findOneByIdOrName.mockRejectedValue(new NotFoundException())
    const admitted = { id: 'box-1', state: BoxState.STARTING, admitted: true } as const

    await expect(waiter.waitForStarted('box-1', 'org-1', 1, undefined, admitted)).rejects.toMatchObject({
      status: 500,
      response: { code: 'internal', boxId: 'box-1' },
    })
  })

  it.each(['fresh', 'timeout'])('[R014] ends an admitted wait with the loss its %s read finds', async (read) => {
    jest.useFakeTimers()
    try {
      const { waiter, boxService } = makeWaiter(BoxState.STARTING)
      boxService.findOneByIdOrName
        .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STARTING })
        .mockRejectedValue(new NotFoundException('Box not found'))
      const admitted = { id: 'box-1', state: BoxState.STARTING, admitted: true } as const
      const seconds = read === 'fresh' ? 30 : 1
      const pending = waiter.waitForStarted('box-1', 'org-1', seconds, undefined, admitted).catch((error) => error)
      await jest.advanceTimersByTimeAsync(read === 'fresh' ? 2000 : 1000)
      expect(await pending).toMatchObject({ status: 500, response: { code: 'internal', boxId: 'box-1' } })
    } finally {
      jest.useRealTimers()
    }
  })

  it('[R017] reports an outage when Redis rejects the state subscription', async () => {
    const { waiter, subscriber } = makeWaiter()
    subscriber.subscribe.mockRejectedValue(Object.assign(new Error('Redis unavailable'), { code: 'ECONNREFUSED' }))

    await expect(waiter.waitForStarted('box-1', 'org-1', 1)).rejects.toMatchObject({
      status: 503,
      response: { code: 'upstream_unavailable' },
      retryAfterSeconds: expect.any(Number),
    })
  })

  it('[R017] refuses on a subscription whose client lost its connection', async () => {
    const { waiter, subscriber, redis } = makeWaiter()
    await waiter.assertSubscribed()

    subscriber.status = 'reconnecting'
    subscriber.subscribe.mockRejectedValue(Object.assign(new Error('Redis unavailable'), { code: 'ECONNREFUSED' }))

    await expect(waiter.assertSubscribed()).rejects.toMatchObject({
      status: 503,
      response: { code: 'upstream_unavailable' },
    })
    expect(redis.duplicate).toHaveBeenCalledTimes(1)
  })

  it('[R038] reports a state conflict discovered on the final read', async () => {
    jest.useFakeTimers()
    try {
      const { waiter, boxService } = makeWaiter()
      boxService.findOneByIdOrName
        .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STARTING })
        .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STARTING })
        .mockResolvedValue({ id: 'box-1', state: BoxState.RESIZING })
      const pending = waiter.waitForStarted('box-1', 'org-1', 1).catch((error) => error)
      await jest.advanceTimersByTimeAsync(1000)
      expect(await pending).toMatchObject({ status: 409, response: { code: 'invalid_state' } })
    } finally {
      jest.useRealTimers()
    }
  })

  it.each(['state', 'desired state'])('observes the %s notification before dashboard enrichment', async (kind) => {
    const { waiter, subscriber } = makeWaiter()
    const onStarted = jest.fn()
    const pending = waiter.waitForStarted('box-1', 'org-1', 5, onStarted)
    await new Promise((resolve) => setImmediate(resolve))

    let release!: () => void
    const metadata = new Promise<void>((resolve) => {
      release = resolve
    })
    const box = { id: 'box-1', state: BoxState.STARTED } as never
    const emitter = { emitBoxStateUpdated: jest.fn(), emitBoxDesiredStateUpdated: jest.fn() }
    const notifications = new NotificationService(
      emitter as never,
      {} as never,
      {
        toBoxDto: async () => {
          await metadata
          return { lastActivityAt: 'enriched' }
        },
      } as never,
      { publish: async (channel: string, message: string) => subscriber.emit('message', channel, message) } as never,
    )
    const dispatch =
      kind === 'state'
        ? notifications.handleBoxStateUpdated({ box, oldState: BoxState.STARTING, newState: BoxState.STARTED })
        : notifications.handleBoxDesiredStateUpdated({
            box,
            oldDesiredState: BoxDesiredState.STOPPED,
            newDesiredState: BoxDesiredState.STARTED,
          })
    const notify = kind === 'state' ? emitter.emitBoxStateUpdated : emitter.emitBoxDesiredStateUpdated
    try {
      expect(onStarted).toHaveBeenCalledTimes(1)
      expect(notify).not.toHaveBeenCalled()
    } finally {
      release()
      await dispatch
      await pending
    }
    expect(notify.mock.calls[0][0]).toEqual({ lastActivityAt: 'enriched' })
  })

  it.each([BoxState.DESTROYING, BoxState.DESTROYED])(
    'loads persisted activity for the %s notification',
    async (state) => {
      const box = { id: 'box-1', state, updatedAt: new Date('2026-12-05T00:00:00Z') } as never
      const boxService = { toBoxDto: jest.fn().mockResolvedValue({ id: 'box-1' }) }
      const notifications = new NotificationService(
        { emitBoxStateUpdated: jest.fn() } as never,
        {} as never,
        boxService as never,
        { publish: jest.fn().mockResolvedValue(1) } as never,
      )

      await notifications.handleBoxStateUpdated({ box, oldState: BoxState.STARTED, newState: state })

      expect(boxService.toBoxDto).toHaveBeenCalledWith(box)
    },
  )

  it('waits through checkpoint import and the stopped state until the Box starts', async () => {
    const { waiter, subscriber, boxService } = makeWaiter(BoxState.RESTORING)
    const started = jest.fn()
    const pending = waiter.waitForStarted('box-1', 'org-1', 5).then(started)
    await new Promise((resolve) => setImmediate(resolve))

    const emit = (state: BoxState) =>
      subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state } }))
    emit(BoxState.STOPPED)
    await new Promise((resolve) => setImmediate(resolve))
    expect(boxService.toBoxDto).not.toHaveBeenCalled()
    emit(BoxState.STARTED)
    await pending
    expect(started).toHaveBeenCalledWith({ id: 'box-1', state: BoxState.STARTED })
  })

  it('rejects instead of returning a non-target state on timeout', async () => {
    jest.useFakeTimers()
    const { waiter } = makeWaiter()
    const pending = expect(waiter.waitForStarted('box-1', 'org-1', 1)).rejects.toThrow(
      'Timed out waiting for box box-1 to reach started',
    )
    await Promise.resolve()
    await jest.advanceTimersByTimeAsync(1000)

    await pending
    jest.useRealTimers()
  })

  /** The state event can go missing; the deadline reads the Box once more before it answers. */
  it('[R019] answers with the Box that reached the target state without an event', async () => {
    jest.useFakeTimers()
    let state = BoxState.STARTING
    const { waiter, boxService } = makeWaiter()
    boxService.findOneByIdOrName.mockImplementation(async () => ({
      id: 'box-1',
      state,
      desiredState: BoxDesiredState.STARTED,
    }))
    const pending = waiter.waitForStarted('box-1', 'org-1', 1)
    await jest.advanceTimersByTimeAsync(0)
    state = BoxState.STARTED
    await jest.advanceTimersByTimeAsync(1000)

    await expect(pending).resolves.toEqual({
      id: 'box-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
    })
    jest.useRealTimers()
  })

  /**
   * The wait is bounded here, not by the box: the pull carries on after the
   * request is answered. A caller told only "timed out" would read that as a
   * stuck box and retry straight into the same wait.
   */
  it('says what the box was waiting on when the wait ends mid-pull', async () => {
    jest.useFakeTimers()
    const progress = { phase: BoxProgressPhase.PREPARING_IMAGE, retryAfterMs: 5000 }
    const { waiter } = makeWaiter(BoxState.CREATING, async (box: any) => ({ ...box, progress }))
    const pending = waiter.waitForStarted('box-1', 'org-1', 1).catch((error) => error)
    await Promise.resolve()
    await jest.advanceTimersByTimeAsync(1000)

    const error = await pending
    expect(error).toBeInstanceOf(BoxPreparingImageTimeoutError)
    expect(error.getStatus()).toBe(HttpStatus.REQUEST_TIMEOUT)
    expect(error.getResponse()).toEqual({
      message: 'Timed out waiting for box box-1 to reach started',
      code: 'timeout',
      progress,
      boxId: 'box-1',
    })
    expect(error.retryAfterSeconds).toBe(5)
    jest.useRealTimers()
  })

  it('keeps the plain timeout when the box was not waiting on an image', async () => {
    jest.useFakeTimers()
    const { waiter } = makeWaiter(BoxState.STARTING)
    const pending = waiter.waitForStarted('box-1', 'org-1', 1).catch((error) => error)
    await Promise.resolve()
    await jest.advanceTimersByTimeAsync(1000)

    const error = await pending
    expect(error).toBeInstanceOf(RequestTimeoutException)
    expect(error).not.toBeInstanceOf(BoxPreparingImageTimeoutError)
    expect(error.getResponse()).toMatchObject({ code: 'timeout', boxId: 'box-1' })
    jest.useRealTimers()
  })

  /**
   * The read that enriches the failure is best-effort. Losing it must not
   * replace a timeout the caller can act on with a database error it cannot.
   */
  it('still times out when it cannot read what the box was waiting on', async () => {
    jest.useFakeTimers()
    const { waiter } = makeWaiter(BoxState.CREATING, async () => {
      throw new Error('catalog unavailable')
    })
    const pending = waiter.waitForStarted('box-1', 'org-1', 1).catch((error) => error)
    await Promise.resolve()
    await jest.advanceTimersByTimeAsync(1000)

    const error = await pending
    expect(error).toBeInstanceOf(RequestTimeoutException)
    expect(error.message).toBe('Timed out waiting for box box-1 to reach started')
    expect(error.getResponse()).toMatchObject({ boxId: 'box-1' })
    jest.useRealTimers()
  })

  /**
   * The enrichment shares the cache lane the diagnostic read found hanging,
   * so it waits inside the same deadline as the read: a hung DTO build
   * settles the plain timeout instead of hanging the last thing that could
   * settle the wait.
   */
  it("still settles at the timeout when the diagnostic read's enrichment hangs", async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter(BoxState.CREATING)
    boxService.toBoxDto.mockImplementation((box: any) =>
      box.state === BoxState.CREATING ? new Promise(() => undefined) : Promise.resolve(box),
    )
    const pending = waiter.waitForStarted('box-1', 'org-1', 1).catch((error) => error)
    await Promise.resolve()
    await jest.advanceTimersByTimeAsync(1_000) // the wait's timeout fires
    await jest.advanceTimersByTimeAsync(2_000) // the diagnostic read's deadline passes

    const error = await pending
    expect(error).toBeInstanceOf(RequestTimeoutException)
    expect(error).not.toBeInstanceOf(BoxPreparingImageTimeoutError)
    expect(error.getResponse()).toMatchObject({ boxId: 'box-1' })
    jest.useRealTimers()
  })
})
