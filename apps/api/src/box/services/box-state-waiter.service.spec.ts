/// <reference lib="es2024.promise" />
/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitter } from 'events'
import { setImmediate as nextTurn } from 'node:timers/promises'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { HttpStatus, Logger, NotFoundException, RequestTimeoutException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { TypedConfigService } from '../../config/typed-config.service'
import { BoxDto } from '../dto/box.dto'
import { BoxProgressPhase } from '../enums/box-progress-phase.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxFailure, BoxReadinessError } from '../errors/box-readiness.error'
import { BoxStateWaiterService, WaitTimeoutDiagnosis } from './box-state-waiter.service'
import { BoxService } from './box.service'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { NotificationService } from '../../notification/services/notification.service'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxliteBoxController } from '../../boxlite-rest/boxlite-box.controller'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { Context } from '../../common/context/context'

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (error: Error) => void
  const promise = new Promise<T>((done, fail) => {
    resolve = done
    reject = fail
  })
  return { promise, resolve, reject }
}

function makeWaiter(initialState = BoxState.STARTING, toBoxDto?: (box: any) => Promise<any>) {
  const subscriber = new EventEmitter() as any
  subscriber.status = 'ready'
  subscriber.connect = jest.fn().mockResolvedValue(undefined)
  subscriber.subscribe = jest.fn().mockResolvedValue(1)
  subscriber.ping = jest.fn().mockResolvedValue('PONG')
  subscriber.disconnect = jest.fn()
  const redis = { duplicate: jest.fn(() => subscriber) } as any
  const boxService = Object.assign(Object.create(BoxService.prototype), {
    findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-1', state: initialState }),
    toBoxDto: jest.fn(toBoxDto ?? (async (box: any) => box)),
    jobRepository: { findOne: async () => ({ status: 'FAILED' }) },
  })
  const config = { get: () => false } as never
  return { waiter: new BoxStateWaiterService(boxService, redis, config), subscriber, boxService, redis }
}

function makeWaiterWithStalledActivity() {
  const harness = makeWaiter()
  const getLastActivityAt = jest.fn(() => new Promise(() => undefined))
  const service = Object.assign(Object.create(BoxService.prototype), {
    boxActivityService: { getLastActivityAt },
    imagePreparationService: { preparingImage: async () => new Set(['box-1']) },
  })
  harness.boxService.toBoxDto.mockImplementation(service.toBoxDto.bind(service))
  return { ...harness, getLastActivityAt }
}

function cachedLookupArgs(returnDestroyed?: boolean) {
  return ['box-1', 'org-1', returnDestroyed, undefined, true, 'id-or-name', expect.any(Object)]
}

describe('BoxStateWaiterService', () => {
  it('diagnoses a missing admitted Box before inspecting a namesake pending deletion', async () => {
    const { waiter, boxService } = makeWaiter()
    const namesake = {
      id: 'other',
      name: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.DESTROYED,
    }
    boxService.findOneByIdOrName.mockImplementation(BoxService.prototype.findOneByIdOrName.bind(boxService))
    boxService.boxRepository = {
      findOne: async ({ where }: { where: { name?: string } }) => (where.name === namesake.name ? namesake : null),
    }
    boxService.jobRepository.findOne = jest.fn().mockResolvedValue(null)

    const initial = { id: 'box-1', admitted: true } as const
    await expect(waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial)).rejects.toMatchObject({
      status: 500,
      response: { boxId: 'box-1', code: 'internal' },
    })
    expect(boxService.jobRepository.findOne).not.toHaveBeenCalled()
  })

  it('rejects a namesake returned while waiting for an admitted Box', async () => {
    const { waiter, boxService } = makeWaiter()
    boxService.findOneByIdOrName.mockResolvedValue({ id: 'different', name: 'box-1', state: BoxState.STARTED })
    const initial = { id: 'box-1', admitted: true } as const
    await expect(waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial)).rejects.toMatchObject({
      status: 500,
      response: { boxId: 'box-1', code: 'internal' },
    })
    expect(boxService.toBoxDto).not.toHaveBeenCalled()
  })

  it.each([true, false])('keeps the creating request private until admission settles (allow=%s)', async (allow) => {
    const { waiter, boxService } = makeWaiter()
    const row = { id: 'box-1', state: BoxState.STARTED, creationAdmission: BoxCreationAdmission.PENDING }
    boxService.create = jest.fn().mockResolvedValue({ ...row, state: BoxState.STARTING })
    boxService.findOneByIdOrName.mockRejectedValue(new Error('not commercially admitted'))
    boxService.findCreatingBox = jest.fn().mockResolvedValue(row)
    const decision = deferred<typeof row>()
    const admission = {
      isEnabled: () => true,
      start: async () => ({
        maxCreatedBoxes: Promise.resolve(10),
        resourceLimits: Promise.resolve({}),
        persistedAdmission: BoxCreationAdmission.PENDING,
        done: jest.fn(),
      }),
      finalize: () => decision.promise,
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const controller = new BoxliteBoxController(
      boxService,
      waiter,
      {} as never,
      {} as never,
      {} as never,
      admission as never,
    )
    const auth = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any
    const pending = controller.createBox(auth, { image: 'alpine:latest' } as any, Context.user())
    const settled = jest.fn()
    void pending.then(settled, settled)
    await nextTurn()
    if (allow) decision.resolve(row)
    else decision.reject(new Error('quota denied'))
    expect(settled).not.toHaveBeenCalled()
    if (allow) await expect(pending).resolves.toMatchObject({ box_id: row.id })
    else await expect(pending).rejects.toThrow('quota denied')
    expect(boxService.findCreatingBox).toHaveBeenCalledWith(row.id, 'org-1')
    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()
  })

  it('can observe a pending speculative startup without granting public access or reading by name', async () => {
    const { waiter, boxService } = makeWaiter()
    const row = { id: 'box-1', organizationId: 'org-1', creationAdmission: 'pending', state: BoxState.STARTED }
    const findOne = jest.fn(async ({ where }) =>
      where.id === row.id && where.organizationId === row.organizationId ? row : null,
    )
    boxService.boxRepository = { findOne }
    boxService.findOneByIdOrName = BoxService.prototype.findOneByIdOrName
    await expect(boxService.findOneByIdOrName(row.id, row.organizationId)).rejects.toThrow(/not commercially admitted/)
    const initial = { id: row.id, admitted: true, speculative: true } as const
    await expect(waiter.waitForStarted(row.id, row.organizationId, 1, undefined, initial)).resolves.toMatchObject({
      id: row.id,
    })
    await expect(waiter.waitForStarted(row.id, 'foreign', 1, undefined, initial)).rejects.toThrow()
    expect(findOne.mock.calls.some(([options]) => options.where.name)).toBe(false)
  })

  it('keeps the post-subscription gap check cached and defers the fresh read', async () => {
    jest.useFakeTimers()
    const { waiter, boxService, subscriber } = makeWaiter()
    const pending = waiter.waitForStarted('box-1', 'org-1', 30).catch((error) => error)
    await jest.advanceTimersByTimeAsync(0)

    expect(boxService.findOneByIdOrName.mock.calls[1]).toEqual(cachedLookupArgs())

    await jest.advanceTimersByTimeAsync(2000)
    expect(boxService.findOneByIdOrName.mock.calls[2]).toEqual(['box-1', 'org-1', undefined, undefined, false])

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await pending
    jest.useRealTimers()
  })

  it.each([404, 500])('rejects a confirmed %i while the cache is stalled', async (status) => {
    jest.useFakeTimers()
    try {
      const { waiter, boxService } = makeWaiter()
      const lookup = boxService.findOneByIdOrName
      lookup.mockReturnValueOnce(new Promise(() => {})).mockRejectedValueOnce(new NotFoundException())
      if (status === 404) lookup.mockResolvedValueOnce({ id: 'box-1', state: BoxState.DESTROYED })
      else lookup.mockRejectedValueOnce(new NotFoundException())
      const refused = jest.fn()
      const initial = { id: 'box-1', state: BoxState.STARTING, admitted: true } as const
      void waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial).catch(refused)
      await jest.advanceTimersByTimeAsync(2000)
      expect(refused).toHaveBeenCalledWith(expect.objectContaining({ status }))
    } finally {
      jest.useRealTimers()
    }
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
    boxService.findOneByIdOrName.mockImplementation((...args: unknown[]) =>
      args[4] === false ? Promise.resolve({ id: 'box-1', state: BoxState.STARTING }) : new Promise(() => undefined),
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

  // A checkpoint restore can fail while its runner notification is still in
  // flight: the ERROR event lands before the wait registers a callback, and
  // pub/sub drops events for boxes with no listener. The immediate re-read —
  // the checkpoint path hands the snapshot over unmarked for exactly this —
  // is what surfaces the failure promptly instead of the 2s backstop.
  it('recovers an ERROR that arrived before registration through the immediate re-read', async () => {
    jest.useFakeTimers()
    const { waiter, subscriber, boxService } = makeWaiter(BoxState.RESTORING)
    // Warm the subscription the way a previous wait would have.
    await (waiter as any).ensureSubscribed()
    // The import fails and the event lands before the wait registers.
    subscriber.emit(
      'message',
      BOX_EVENT_CHANNEL,
      JSON.stringify({ box: { id: 'box-1', state: BoxState.ERROR, errorReason: 'checkpoint import failed' } }),
    )
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-1',
      state: BoxState.ERROR,
      errorReason: 'checkpoint import failed',
    })

    const pending = waiter
      .waitForStarted('box-1', 'org-1', 30, undefined, { id: 'box-1', state: BoxState.RESTORING })
      .catch((error) => error)
    await jest.advanceTimersByTimeAsync(0)

    // The re-read ran on the cached lane and settled the failure before the
    // 2s fresh-read backstop could fire.
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith(...cachedLookupArgs())
    const error = await pending
    expect(error).toBeInstanceOf(BoxReadinessError)
    expect(error.getResponse()).toMatchObject({ code: 'internal', boxId: 'box-1' })
    jest.useRealTimers()
  })

  it('attaches an error handler to the subscriber connection', async () => {
    const { waiter, subscriber } = makeWaiter()
    await waiter.waitForStarted('box-1', 'org-1', 1).catch(() => undefined)

    expect(subscriber.listenerCount('error')).toBeGreaterThan(0)
    waiter.onModuleDestroy()
  })

  it.each([1, 3])('resubscribes after %i failed boot subscription attempts', async (failures) => {
    jest.useFakeTimers()
    const { waiter, subscriber, redis } = makeWaiter()
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const destroy = jest.fn(() => subscriber.emit('close'))
    subscriber.stream = { destroy }
    for (let i = 0; i < failures; i++) subscriber.subscribe.mockRejectedValueOnce(new Error('connection refused'))
    try {
      waiter.onModuleInit()
      for (let i = 0; i < failures; i++) {
        await jest.advanceTimersByTimeAsync(0)
        expect(destroy).toHaveBeenCalledTimes(i + 1)
        subscriber.stream = { destroy }
        subscriber.emit('ready')
      }
      await jest.advanceTimersByTimeAsync(5_000)
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('connection refused'))
      expect(subscriber.subscribe).toHaveBeenCalledTimes(failures + 1)
      expect(subscriber.ping).toHaveBeenCalledTimes(1)
      expect(redis.duplicate).toHaveBeenCalledTimes(1)
    } finally {
      waiter.onModuleDestroy()
      warn.mockRestore()
      jest.useRealTimers()
    }
  })

  it.each([false, true])('configures the startup subscription with SKIP_CONNECTIONS=%s', async (skipConnections) => {
    const { subscriber, boxService, redis } = makeWaiter()
    const connection = deferred<void>()
    subscriber.connect.mockReturnValue(connection.promise)
    const module = await Test.createTestingModule({
      providers: [
        BoxStateWaiterService,
        { provide: BoxService, useValue: boxService },
        { provide: getRedisConnectionToken(), useValue: redis },
        { provide: TypedConfigService, useValue: { get: () => skipConnections } },
      ],
    }).compile()
    try {
      await module.init()
      expect(subscriber.connect).toHaveBeenCalledTimes(skipConnections ? 0 : 1)
      if (skipConnections) return
      expect(redis.duplicate).toHaveBeenCalledWith(
        expect.objectContaining({ commandTimeout: 1_000, enableAutoPipelining: false }),
      )

      connection.resolve()
      await new Promise((resolve) => setImmediate(resolve))
      expect(subscriber.subscribe).toHaveBeenCalledWith(BOX_EVENT_CHANNEL)

      const waiter = module.get(BoxStateWaiterService)
      const pending = waiter.waitForStartedOrCurrent({ id: 'box-1', state: BoxState.STARTING } as never, 'org-1', 1)
      const started = { id: 'box-1', state: BoxState.STARTED }
      subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: started }))

      await expect(pending).resolves.toEqual(started)
      expect(redis.duplicate).toHaveBeenCalledTimes(1)
    } finally {
      connection.resolve()
      await module.close()
    }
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
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith(...cachedLookupArgs())

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await expect(pending).resolves.toEqual({ id: 'box-1', state: BoxState.STARTED })
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    jest.useRealTimers()
  })

  // A freshFromInsert box was INSERTed by this request: the shared cache cannot
  // hold an entry yet, so the post-subscribe cached re-read would always be a
  // cache miss plus a backfill SET. Once the subscription is already
  // established (a previous wait warmed it), the re-read is skipped entirely —
  // the wait settles on the state event and the process never touches Redis
  // for this box.
  it('skips the cached re-read for a freshFromInsert snapshot and settles on the event', async () => {
    jest.useFakeTimers()
    const { waiter, subscriber, boxService } = makeWaiter()
    // Warm the subscription the way a previous wait would have.
    await (waiter as any).ensureSubscribed()
    const initial = { id: 'box-1', state: BoxState.CREATING, freshFromInsert: true }
    const pending = waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial)
    await jest.advanceTimersByTimeAsync(0)

    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()

    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await expect(pending).resolves.toEqual({ id: 'box-1', state: BoxState.STARTED })
    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()
    jest.useRealTimers()
  })

  // With the subscription still pending (a delayed SUBSCRIBE acknowledgement),
  // events published before the ack are lost to pub/sub for good — the re-read
  // is the only prompt recovery, so it runs even for a freshFromInsert snapshot
  // and settles the wait before the 2s fresh-read backstop fires.
  it('keeps the cached re-read while the subscription is still pending, even for freshFromInsert', async () => {
    jest.useFakeTimers()
    const { waiter, subscriber, boxService } = makeWaiter()
    let resolveSubscribe!: (value: number) => void
    subscriber.subscribe = jest
      .fn()
      .mockImplementation(() => new Promise<number>((resolve) => (resolveSubscribe = resolve)))
    boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-1', state: BoxState.STARTED })
    const pending = waiter.waitForStarted('box-1', 'org-1', 30, undefined, {
      id: 'box-1',
      state: BoxState.CREATING,
      freshFromInsert: true,
    })
    await jest.advanceTimersByTimeAsync(0)

    resolveSubscribe(1)
    await jest.advanceTimersByTimeAsync(0)
    // The re-read ran on the cached lane despite freshFromInsert...
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith(...cachedLookupArgs())
    // ...and settled the wait before the 2s fresh-read backstop could fire.
    await expect(pending).resolves.toEqual({ id: 'box-1', state: BoxState.STARTED })
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    jest.useRealTimers()
  })

  // The 2s fresh read stays armed as the only backstop: if the event is lost or
  // the box settles into a failed state without an event, the fresh read still
  // surfaces the true state, so skipping the cached re-read cannot strand the
  // wait.
  it('keeps the 2s fresh read as the only backstop for a freshFromInsert wait', async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    // Warm the subscription the way a previous wait would have.
    await (waiter as any).ensureSubscribed()
    const initial = { id: 'box-1', state: BoxState.CREATING, freshFromInsert: true }
    const pending = waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial)
    await jest.advanceTimersByTimeAsync(0)
    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()

    boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-1', state: BoxState.STARTED })
    await jest.advanceTimersByTimeAsync(2000)

    await expect(pending).resolves.toEqual({ id: 'box-1', state: BoxState.STARTED })
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('box-1', 'org-1', undefined, undefined, false)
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

  const pullReason =
    "Failed to pull image 'docker.io/library/alpine:latest': registry-1.docker.io has no such image (MANIFEST_UNKNOWN). Check the repository and the tag."
  it.each<[BoxFailure, number, string]>([
    [{ failureCode: 'engine_unavailable' }, 503, 'engine_unavailable'],
    [{ failureCode: 'image_pull_failed' }, 422, 'image_pull_failed'],
    [{ failureCode: 'resource_exhausted' }, 429, 'resource_exhausted'],
    [{ failureCode: 'invalid_argument', recoverable: true }, 400, 'invalid_argument'],
    [{ failureCode: 'invalid_state' }, 409, 'invalid_state'],
    [{}, 500, 'internal'],
    [{ failureCode: 'RUNNER_API_ERROR' }, 500, 'internal'],
    [{ failureCode: 'internal', errorReason: pullReason, recoverable: true }, 500, 'internal'],
    [{ failureCode: null, errorReason: pullReason }, 422, 'image_pull_failed'],
    [{ failureCode: null, recoverable: true }, 429, 'resource_exhausted'],
  ])('reports the initial failure %p as %i %s', async (failure, status, code) => {
    const { waiter, boxService } = makeWaiter()
    const box = { id: 'box-1', state: BoxState.ERROR, errorReason: 'runner has not declared filestore', ...failure }
    boxService.findOneByIdOrName.mockResolvedValue(box)

    const error = await waiter.waitForStarted('box-1', 'org-1', 1).catch((failure) => failure)
    expect(error).toBeInstanceOf(BoxReadinessError)
    expect(error.getStatus()).toBe(status)
    expect(error.getResponse()).toMatchObject({
      message: `Box state transition failed: ${box.errorReason}`,
      code,
      recoverable: failure.recoverable === true,
      boxId: box.id,
    })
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

  it('keeps an initial failure even when the diagnostic read sees a recovered Box', async () => {
    const { waiter } = makeWaiter(BoxState.STARTED)
    const snapshot = { id: 'box-1', state: BoxState.ERROR }
    await expect(waiter.waitForStarted('box-1', 'org-1', 1, undefined, snapshot)).rejects.toBeInstanceOf(
      BoxReadinessError,
    )
  })

  it('reads the recorded cause when the initial ERROR came from a DTO', async () => {
    const { waiter, boxService } = makeWaiter(BoxState.ERROR)
    const snapshot = { id: 'box-1', state: BoxState.ERROR }
    boxService.findOneByIdOrName.mockResolvedValue({ ...snapshot, failureCode: 'engine_unavailable' })

    await expect(waiter.waitForStarted('box-1', 'org-1', 1, undefined, snapshot)).rejects.toMatchObject({
      status: 503,
      response: { code: 'engine_unavailable', boxId: 'box-1' },
    })
  })

  const deleting = BoxDesiredState.DESTROYED
  it('does not accept a stale STARTED read while diagnosing a deletion failure', async () => {
    const { waiter, subscriber, boxService } = makeWaiter()
    const job = Promise.withResolvers<{ status: string }>()
    boxService.jobRepository.findOne = () => job.promise
    const read = Promise.withResolvers<{ id: string; state: BoxState }>()
    boxService.findOneByIdOrName.mockReturnValueOnce(read.promise)
    const pending = waiter.waitForStarted('box-1', 'org-1', 5, undefined, { id: 'box-1', state: BoxState.STARTING })
    await nextTurn()
    const box = { id: 'box-1', state: BoxState.ERROR, desiredState: deleting }
    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box }))
    read.resolve({ id: 'box-1', state: BoxState.STARTED })
    await nextTurn()
    job.resolve({ status: 'FAILED' })
    await expect(pending).rejects.toMatchObject({ response: { jobStatus: 'FAILED' } })
  })

  it.each([
    [
      { state: BoxState.ERROR, desiredState: deleting, failureCode: 'engine_unavailable' },
      503,
      { code: 'engine_unavailable', jobStatus: 'FAILED' },
    ],
    [{ state: BoxState.DESTROYING, desiredState: deleting }, 409, { code: 'invalid_state' }],
    [{ state: BoxState.DESTROYED, desiredState: deleting }, 404, { code: 'not_found' }],
  ])('rejects a start on event %p with status %i', async (event, status, response) => {
    const { waiter, subscriber } = makeWaiter()
    const pending = expect(waiter.waitForStarted('box-1', 'org-1', 1)).rejects.toMatchObject({
      status,
      response: { boxId: 'box-1', ...response },
    })
    await nextTurn()
    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', ...event } }))
    await pending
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

  it.each([
    [BoxState.STARTED, BoxDesiredState.STOPPED],
    [BoxState.STOPPED, BoxDesiredState.STARTED],
  ])('uses the stored %s state from the deadline lookup', async (state, desiredState) => {
    jest.useFakeTimers()
    try {
      const { waiter, boxService } = makeWaiter()
      const onStarted = jest.fn()
      const pending =
        state === BoxState.STARTED
          ? waiter.waitForStarted('box-1', 'org-1', 30, onStarted)
          : waiter.waitForStopped('box-1', 'org-1', 30)
      const result = pending.catch((error: unknown) => error)
      await jest.advanceTimersByTimeAsync(2_000)

      boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-1', state, desiredState })
      await jest.advanceTimersByTimeAsync(28_000)

      await expect(result).resolves.toMatchObject({ id: 'box-1', state })
      expect(boxService.findOneByIdOrName).toHaveBeenLastCalledWith(...cachedLookupArgs(true))
      expect(onStarted).toHaveBeenCalledTimes(state === BoxState.STARTED ? 1 : 0)
    } finally {
      jest.useRealTimers()
    }
  })

  it('uses the update time for strict deadline success without waiting for activity', async () => {
    jest.useFakeTimers()
    const { waiter, boxService, getLastActivityAt } = makeWaiterWithStalledActivity()
    try {
      const updatedAt = new Date('2026-01-01T00:00:00Z')
      const pending = waiter.waitForStarted('box-1', 'org-1', 30).catch((error: unknown) => error)
      await jest.advanceTimersByTimeAsync(2_000)
      boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-1', state: BoxState.STARTED, updatedAt })
      await jest.advanceTimersByTimeAsync(30_000)

      await expect(pending).resolves.toMatchObject({ state: BoxState.STARTED, lastActivityAt: updatedAt.toISOString() })
      expect(getLastActivityAt).not.toHaveBeenCalled()
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it.each([
    { state: BoxState.STARTED, lastActivityAt: '2026-01-01T00:01:00.000Z' },
    { state: BoxState.STARTED, lastActivityAt: undefined },
    { state: BoxState.STARTING, lastActivityAt: '2026-01-01T00:01:00.000Z' },
  ])('reuses Dashboard activity $lastActivityAt at the $state deadline', async ({ state, lastActivityAt }) => {
    jest.useFakeTimers()
    const { waiter, boxService, getLastActivityAt } = makeWaiterWithStalledActivity()
    try {
      const initial = { id: 'box-1', state: BoxState.STOPPED, lastActivityAt } as BoxDto
      boxService.findOneByIdOrName.mockResolvedValue({ id: initial.id, state, updatedAt: new Date() })
      const result = waiter.waitForStartedOrCurrent(initial, 'org-1', 30)
      await jest.advanceTimersByTimeAsync(30_000)

      expect(getLastActivityAt).not.toHaveBeenCalled()
      await expect(result).resolves.toMatchObject({ state, lastActivityAt })
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it('still reads current activity when Dashboard receives a startup event', async () => {
    const { waiter, subscriber, getLastActivityAt } = makeWaiterWithStalledActivity()
    try {
      const initial = { id: 'box-1', state: BoxState.STARTING, lastActivityAt: '2026-01-01T00:00:00.000Z' } as BoxDto
      const activity = new Date('2026-01-01T00:01:00Z')
      getLastActivityAt.mockResolvedValueOnce(activity)
      const result = waiter.waitForStartedOrCurrent(initial, 'org-1', 30)
      const box = { id: initial.id, state: BoxState.STARTED, updatedAt: new Date() }
      subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box }))

      await expect(result).resolves.toMatchObject({ state: BoxState.STARTED, lastActivityAt: activity.toISOString() })
      expect(getLastActivityAt).toHaveBeenCalledTimes(1)
    } finally {
      waiter.onModuleDestroy()
    }
  })

  it('rejects a failed Dashboard recovery before reading activity at the deadline', async () => {
    jest.useFakeTimers()
    const { waiter, boxService, getLastActivityAt } = makeWaiterWithStalledActivity()
    try {
      const initial = { id: 'box-1', state: BoxState.STARTING } as BoxDto
      boxService.findOneByIdOrName.mockResolvedValue({
        id: initial.id,
        state: BoxState.ERROR,
        errorReason: 'runner lost',
      })
      const result = expect(waiter.waitForStartedOrCurrent(initial, 'org-1', 30)).rejects.toMatchObject({
        status: HttpStatus.BAD_REQUEST,
        message: 'Box failed to start: runner lost',
      })
      await jest.advanceTimersByTimeAsync(30_000)
      await result
      expect(getLastActivityAt).not.toHaveBeenCalled()
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it('keeps the initial activity when Dashboard falls back to the latest event', async () => {
    jest.useFakeTimers()
    const { waiter, boxService, subscriber, getLastActivityAt } = makeWaiterWithStalledActivity()
    try {
      const lastActivityAt = '2026-01-01T00:01:00.000Z'
      const initial = { id: 'box-1', state: BoxState.STOPPED, lastActivityAt } as BoxDto
      boxService.findOneByIdOrName.mockRejectedValue(new Error('lookup failed'))
      const result = waiter.waitForStartedOrCurrent(initial, 'org-1', 30)
      const box = { id: initial.id, state: BoxState.STARTING, updatedAt: new Date() }
      subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box }))
      await jest.advanceTimersByTimeAsync(30_000)

      expect(getLastActivityAt).not.toHaveBeenCalled()
      await expect(result).resolves.toMatchObject({ state: BoxState.STARTING, lastActivityAt })
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it.each([
    [500, 'internal'],
    [404, 'not_found'],
  ] as const)('confirms an admitted Box missing at the deadline before reporting %i', async (status, code) => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    try {
      const initial = { id: 'box-1', state: BoxState.STARTING, admitted: true } as const
      const result = waiter.waitForStarted('box-1', 'org-1', 30, undefined, initial).catch((error) => error)
      await jest.advanceTimersByTimeAsync(2_000)
      const lookup = boxService.findOneByIdOrName
      lookup.mockRejectedValueOnce(new NotFoundException())
      if (status === 404) lookup.mockResolvedValueOnce({ id: initial.id, state: BoxState.DESTROYED })
      else lookup.mockRejectedValueOnce(new NotFoundException())
      await jest.advanceTimersByTimeAsync(28_000)

      const error = await result
      expect(error.getStatus()).toBe(status)
      expect(error).toBeInstanceOf(WaitTimeoutDiagnosis)
      expect(error.getResponse()).toMatchObject({ code, boxId: initial.id })
      expect(lookup.mock.calls.slice(-2)).toEqual([
        cachedLookupArgs(true),
        [initial.id, 'org-1', true, undefined, false],
      ])
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it('skips the readiness callback if admission aborts during the deadline lookup', async () => {
    jest.useFakeTimers()
    const { waiter, boxService } = makeWaiter()
    try {
      const controller = new AbortController()
      const onStarted = jest.fn()
      const pending = waiter.waitForStarted('box-1', 'org-1', 30, onStarted, undefined, controller.signal)
      await jest.advanceTimersByTimeAsync(2_000)
      const lookup = deferred<{ id: string; state: BoxState }>()
      boxService.findOneByIdOrName.mockReturnValueOnce(lookup.promise)
      await jest.advanceTimersByTimeAsync(28_000)
      expect(boxService.findOneByIdOrName).toHaveBeenLastCalledWith(...cachedLookupArgs(true))

      controller.abort()
      lookup.resolve({ id: 'box-1', state: BoxState.STARTED })
      await expect(pending).resolves.toMatchObject({ state: BoxState.STARTED })
      expect(onStarted).not.toHaveBeenCalled()
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it('lets the deadline lookup settle a wait even when the first subscription is pending', async () => {
    jest.useFakeTimers()
    try {
      const { waiter, subscriber, boxService } = makeWaiter()
      const subscription = deferred<number>()
      subscriber.subscribe.mockReturnValue(subscription.promise)
      const settled = jest.fn()
      const pending = waiter.waitForStarted('box-1', 'org-1', 30).then(settled, settled)
      try {
        await jest.advanceTimersByTimeAsync(2_000)
        boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-1', state: BoxState.STARTED })
        await jest.advanceTimersByTimeAsync(28_000)

        expect(settled).toHaveBeenCalledWith({ id: 'box-1', state: BoxState.STARTED })
        expect(boxService.findOneByIdOrName).toHaveBeenLastCalledWith(...cachedLookupArgs(true))
      } finally {
        subscription.resolve(1)
        await jest.advanceTimersByTimeAsync(30_000)
        await pending
      }
    } finally {
      jest.useRealTimers()
    }
  })

  it.each(['event', 'read success', 'read failure'])(
    'ignores a late %s once the deadline lookup has started',
    async (lateObservation) => {
      jest.useFakeTimers()
      try {
        const { waiter, subscriber, boxService } = makeWaiter()
        const afterSubscription = deferred<{ id: string; state: BoxState }>()
        boxService.findOneByIdOrName
          .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STARTING })
          .mockReturnValueOnce(afterSubscription.promise)
        const onStarted = jest.fn()
        const result = waiter.waitForStarted('box-1', 'org-1', 30, onStarted).catch((error: unknown) => error)
        await jest.advanceTimersByTimeAsync(2_000)

        const deadlineLookup = deferred<{ id: string; state: BoxState; errorReason: string }>()
        boxService.findOneByIdOrName.mockReturnValueOnce(deadlineLookup.promise)
        await jest.advanceTimersByTimeAsync(28_000)
        expect(boxService.findOneByIdOrName).toHaveBeenLastCalledWith(...cachedLookupArgs(true))

        const started = { id: 'box-1', state: BoxState.STARTED }
        if (lateObservation === 'event') {
          subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: started }))
          afterSubscription.resolve({ ...started, state: BoxState.STARTING })
        } else if (lateObservation === 'read success') {
          afterSubscription.resolve(started)
        } else {
          afterSubscription.reject(new Error('earlier lookup failed'))
        }
        await jest.advanceTimersByTimeAsync(0)
        deadlineLookup.resolve({ id: 'box-1', state: BoxState.ERROR, errorReason: 'runner lost' })

        const error = (await result) as WaitTimeoutDiagnosis
        expect(error).toBeInstanceOf(WaitTimeoutDiagnosis)
        expect(error.getResponse()).toMatchObject({ code: 'internal', boxId: 'box-1' })
        expect(onStarted).not.toHaveBeenCalled()
      } finally {
        jest.useRealTimers()
      }
    },
  )

  it.each(['initial read', 'post-subscription read', 'event'])(
    'completes the stop wait from the %s when another request has already submitted Start',
    async (observation) => {
      jest.useFakeTimers()
      const { waiter, subscriber, boxService } = makeWaiter(BoxState.STOPPING)
      try {
        const stopped = { id: 'box-1', state: BoxState.STOPPED, desiredState: BoxDesiredState.STARTED }
        if (observation === 'initial read') boxService.findOneByIdOrName.mockResolvedValueOnce(stopped)
        if (observation === 'post-subscription read') {
          boxService.findOneByIdOrName
            .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STOPPING })
            .mockResolvedValueOnce(stopped)
        }
        const completed = jest.fn()
        const pending = waiter.waitForStopped('box-1', 'org-1', 30).then(completed, completed)
        await jest.advanceTimersByTimeAsync(0)
        if (observation === 'event') {
          subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: stopped }))
          await jest.advanceTimersByTimeAsync(0)
        }

        try {
          expect(completed).toHaveBeenCalledWith(stopped)
        } finally {
          await jest.advanceTimersByTimeAsync(30_000)
          await pending
        }
      } finally {
        waiter.onModuleDestroy()
        jest.useRealTimers()
      }
    },
  )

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

  /**
   * The wait is bounded here, not by the box: the pull carries on after the
   * request is answered. A caller told only "timed out" would read that as a
   * stuck box and retry straight into the same wait.
   */
  it('keeps image progress and Retry-After when the activity store stalls', async () => {
    jest.useFakeTimers()
    const { waiter, boxService, getLastActivityAt } = makeWaiterWithStalledActivity()
    try {
      const box = { id: 'box-1', state: BoxState.CREATING, updatedAt: new Date() }
      boxService.findOneByIdOrName.mockResolvedValue(box)
      const pending = waiter.waitForStarted(box.id, 'org-1', 1).catch((error) => error)
      await jest.advanceTimersByTimeAsync(3_000)

      const error = await pending
      expect(error).toBeInstanceOf(BoxPreparingImageTimeoutError)
      expect(error.getStatus()).toBe(HttpStatus.REQUEST_TIMEOUT)
      expect(error.getResponse()).toEqual({
        message: 'Timed out waiting for box box-1 to reach started',
        code: 'timeout',
        progress: { phase: BoxProgressPhase.PREPARING_IMAGE, retryAfterMs: 5000 },
        boxId: box.id,
      })
      expect(error.retryAfterSeconds).toBe(5)
      expect(getLastActivityAt).not.toHaveBeenCalled()
      expect(boxService.toBoxDto).toHaveBeenCalledWith(box, { lastActivityAt: box.updatedAt })
    } finally {
      waiter.onModuleDestroy()
      jest.useRealTimers()
    }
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
