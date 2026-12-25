/// <reference lib="es2024.promise" />
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import {
  boxLookupCacheKeyByAuthToken,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
  boxOrgIdCacheKeyById,
  boxOrgIdCacheKeyByName,
} from '../utils/box-lookup-cache.util'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'

describe('BoxLookupCacheInvalidationService exec snapshots', () => {
  const snapshot = (overrides: Record<string, unknown> = {}) => ({
    id: 'box-1',
    organizationId: 'org-1',
    name: 'my-box',
    runnerId: 'runner-1',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    pending: false,
    autoResume: true,
    autoStop: 0,
    creationAdmission: BoxCreationAdmission.ADMITTED,
    ownerId: null,
    updatedAt: Date.parse('2026-12-05T00:00:00Z'),
    ...overrides,
  })

  function makeSnapshotService() {
    const pipeline = {
      eval: jest.fn(),
      del: jest.fn(),
      exec: jest.fn().mockResolvedValue([]),
    }
    pipeline.eval.mockReturnValue(pipeline)
    const get = jest.fn()
    const del = jest.fn().mockResolvedValue(1)
    const service = new BoxLookupCacheInvalidationService(
      { queryResultCache: {} } as any,
      {
        pipeline: () => pipeline,
        get,
        del,
      } as any,
    )
    return { service, pipeline, get, del }
  }

  it('writes the exec snapshot through and invalidates the lookup cache ids', async () => {
    const { service, pipeline, del } = makeSnapshotService()
    await service.invalidateAndWait({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(pipeline.eval).toHaveBeenCalledTimes(1)
    const [script, keyCount, key, wmKey, raw, ttl, wmTtl] = pipeline.eval.mock.calls[0]
    expect(script).toContain('existing.updatedAt > incoming.updatedAt')
    expect(script).toContain('not existingReady')
    // The ordering fence (watermark) must outlive the projection: the guard
    // reads KEYS[2] whenever the projection is missing or unparseable.
    expect(script).toContain("redis.call('GET', KEYS[2])")
    expect(script).toContain("redis.call('SET', KEYS[2], tostring(incoming.updatedAt)")
    expect(keyCount).toBe(2)
    expect(key).toBe('box:exec-snapshot:v1:box-1')
    expect(wmKey).toBe('box:exec-snapshot-wm:v1:box-1')
    expect(JSON.parse(raw)).toEqual(snapshot())
    expect(ttl).toBe(10_000)
    expect(wmTtl).toBe(3_600_000)
    // One exec for the snapshot script pipeline; the lookup keys ride a single
    // multi-key DEL (one server-side command) instead of a per-key pipeline.
    expect(pipeline.exec).toHaveBeenCalledTimes(1)
    expect(pipeline.del).not.toHaveBeenCalled()
    const [firstDelKey, ...restDelKeys] = del.mock.calls[0]
    expect(firstDelKey).toBe(
      `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-1', returnDestroyed: false, id: 'box-1' })}`,
    )
    expect(restDelKeys).toEqual(
      expect.arrayContaining([
        `typeorm:${boxLookupCacheKeyByName({ organizationId: 'org-1', returnDestroyed: false, boxName: 'my-box' })}`,
      ]),
    )
  })

  it('invalidates only the authToken lookup key through invalidateAuthToken', async () => {
    const { service, pipeline } = makeSnapshotService()

    service.invalidateAuthToken('token-1')

    expect(pipeline.eval).not.toHaveBeenCalled()
    expect(pipeline.del).toHaveBeenCalledWith(`typeorm:${boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })}`)
  })

  it('logs a fallback DEL failure instead of swallowing it', async () => {
    const { service, pipeline, del } = makeSnapshotService()
    pipeline.exec.mockRejectedValue(new Error('Redis unavailable'))
    del.mockRejectedValue(new Error('connection gone'))
    const warn = jest.spyOn((service as unknown as { logger: { warn: jest.Mock } }).logger, 'warn')

    await service.invalidateAndWait({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(warn).toHaveBeenCalledWith(expect.stringContaining('Fallback DEL of exec admission snapshot'))
  })

  it.each(['rejected', 'command-error'])('deletes an old snapshot on pipeline %s', async (failure) => {
    const { service, pipeline, del } = makeSnapshotService()
    if (failure === 'rejected') pipeline.exec.mockRejectedValue(new Error('Redis unavailable'))
    else pipeline.exec.mockResolvedValue([[new Error('invalid script'), null]])

    await service.invalidateAndWait({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(del).toHaveBeenCalledWith('box:exec-snapshot:v1:box-1')
  })

  it('returns a ready snapshot for the same organization', async () => {
    const { service, get } = makeSnapshotService()
    get.mockResolvedValue(JSON.stringify(snapshot()))

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toEqual(snapshot())
  })

  it.each([
    ['a pending admission', BoxCreationAdmission.PENDING],
    ['a rejected admission', BoxCreationAdmission.REJECTED],
  ])('falls back for %s', async (_name, admission) => {
    const { service, get } = makeSnapshotService()
    get.mockResolvedValue(JSON.stringify(snapshot({ creationAdmission: admission })))

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toBeNull()
  })

  // A legacy snapshot carries no admission value at all (pre-admission
  // writers) and must keep passing; only an explicit non-admitted value gates.
  it('passes a snapshot without the admission field through as legacy', async () => {
    const { service, get } = makeSnapshotService()
    const legacy = snapshot()
    delete (legacy as Record<string, unknown>).creationAdmission
    get.mockResolvedValue(JSON.stringify(legacy))

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toEqual(legacy)
  })

  it('keeps the owner of a private Box, so exec can refuse everyone else', async () => {
    const { service, pipeline, get } = makeSnapshotService()
    await service.invalidateAndWait({ ...snapshot({ ownerId: 'ana' }), updatedAt: new Date(snapshot().updatedAt) })
    get.mockResolvedValue(pipeline.eval.mock.calls[0][4])

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toMatchObject({ ownerId: 'ana' })
  })

  it('does not use a snapshot that does not say who owns the Box', async () => {
    const { service, get } = makeSnapshotService()
    get.mockResolvedValue(JSON.stringify(snapshot({ ownerId: undefined })))

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toBeNull()
  })

  it('gates a pending snapshot it wrote through itself', async () => {
    const { service, pipeline, get } = makeSnapshotService()
    await service.invalidateAndWait({
      ...snapshot({ creationAdmission: BoxCreationAdmission.PENDING }),
      updatedAt: new Date(snapshot().updatedAt),
    })

    expect(pipeline.eval).toHaveBeenCalledTimes(1)
    const raw = pipeline.eval.mock.calls[0][4] as string
    expect(JSON.parse(raw)).toMatchObject({ creationAdmission: BoxCreationAdmission.PENDING })
    get.mockResolvedValue(raw)

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toBeNull()
  })

  it.each([
    ['another organization', { organizationId: 'org-2' }],
    ['a stopped desired state', { desiredState: BoxDesiredState.STOPPED }],
    ['pending work', { pending: true }],
    ['a missing runner', { runnerId: undefined }],
  ])('falls back for %s', async (_name, override) => {
    const { service, get } = makeSnapshotService()
    get.mockResolvedValue(JSON.stringify(snapshot(override)))

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toBeNull()
  })

  it.each(['not-json', Error('Redis unavailable')])('falls back on read failure: %s', async (failure) => {
    const { service, get } = makeSnapshotService()
    if (failure instanceof Error) get.mockRejectedValue(failure)
    else get.mockResolvedValue(failure)

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toBeNull()
  })
})

describe('BoxLookupCacheInvalidationService', () => {
  // Multi-key DEL first: one command names all keys, so the server executes one
  // command instead of N. Redis Cluster rejects it with CROSSSLOT when the keys
  // span slots; the service then latches off and falls back to the per-key
  // pipeline (the pre-existing shape this file also covers). `mode` picks which
  // behavior the variadic DEL mock exhibits.
  function makeService(mode: 'ok' | 'crossslot' | 'transient' | 'silent' = 'ok') {
    const del = jest.fn()
    const exec = jest.fn().mockResolvedValue([[null, 1]])
    const crossslot = new Error("CROSSSLOT Keys in request don't hash to the same slot")
    const redisDel = jest.fn()
    if (mode === 'ok') redisDel.mockResolvedValue(1)
    if (mode === 'crossslot') redisDel.mockRejectedValue(crossslot)
    if (mode === 'transient') redisDel.mockRejectedValue(new Error('Redis unavailable'))
    if (mode === 'silent') redisDel.mockImplementation(() => new Promise<number>(() => undefined))
    const redis = { pipeline: jest.fn(() => ({ del, exec })), del: redisDel }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: {} } as any, redis as any)
    return { service, redis, del, exec, redisDel }
  }

  it('deletes the exact auth-token key without a Redis key scan', async () => {
    const { service, del, exec } = makeService()

    void service.invalidateAndWait({ authToken: 'token-1' })
    await Promise.resolve()

    expect(del).toHaveBeenCalledTimes(1)
    expect(del).toHaveBeenCalledWith(`typeorm:${boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })}`)
    expect(exec).toHaveBeenCalledTimes(1)
  })

  // A full Box entity always carries its authToken, so this shape — what the
  // checkpoint transition callers pass — must delete the lookup keys AND the
  // token key, not bail out after the token alone. One multi-key DEL names them
  // all in a single server-side command.
  it('deletes lookup keys and the token key in one multi-key DEL when a full box is passed', async () => {
    const { service, redisDel, del, exec } = makeService()

    void service.invalidateAndWait({
      id: 'box-1',
      organizationId: 'org-1',
      name: 'name-1',
      authToken: 'token-1',
    })
    await Promise.resolve()

    expect(redisDel).toHaveBeenCalledTimes(1)
    const keys = redisDel.mock.calls[0]
    expect(keys).toEqual(
      expect.arrayContaining([
        `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-1', returnDestroyed: false, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyByName({ organizationId: 'org-1', returnDestroyed: false, boxName: 'name-1' })}`,
        `typeorm:${boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })}`,
      ]),
    )
    expect(del).not.toHaveBeenCalled()
    expect(exec).not.toHaveBeenCalled()
  })

  // Redis Cluster rejects the multi-key DEL with CROSSSLOT when the keys span
  // slots. The service must latch off after the first rejection — no repeated
  // failing attempts — and serve every later invalidation through the per-key
  // pipeline.
  it('latches off after a CROSSSLOT rejection and issues only per-key DELs afterwards', async () => {
    const { service, redisDel, del } = makeService('crossslot')

    void service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })
    await new Promise((resolve) => setImmediate(resolve))
    const perKeyAfterFirst = del.mock.calls.length

    void service.invalidateAndWait({ id: 'box-2', organizationId: 'org-1', name: 'name-2' })
    await new Promise((resolve) => setImmediate(resolve))

    expect(redisDel).toHaveBeenCalledTimes(1)
    expect(del.mock.calls.length).toBeGreaterThan(perKeyAfterFirst)
  })

  // A transient multi-key failure (timeout, network blip) is not a capability
  // signal: DEL is idempotent, so the fallback re-issues per key for this round
  // but the next invalidation tries the multi-key DEL again.
  it('falls back per key on a transient failure without latching', async () => {
    const { service, redisDel } = makeService('transient')

    void service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })
    await new Promise((resolve) => setImmediate(resolve))
    void service.invalidateAndWait({ id: 'box-2', organizationId: 'org-1', name: 'name-2' })
    await new Promise((resolve) => setImmediate(resolve))

    expect(redisDel).toHaveBeenCalledTimes(2)
  })

  it('retries a Redis error with the local timeout message while time remains', async () => {
    const { service, redisDel, exec } = makeService()
    redisDel.mockRejectedValueOnce(new Error('Box lookup cache invalidation DEL timed out'))

    await service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })
    expect(exec).toHaveBeenCalledTimes(1)
    await service.invalidateAndWait({ id: 'box-2', organizationId: 'org-1', name: 'name-2' })
    expect(redisDel).toHaveBeenCalledTimes(2)
    expect(exec).toHaveBeenCalledTimes(1)
  })

  it('clears the timeout when the multi-key delete succeeds first', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis, redisDel } = makeService()
      const pending = Promise.withResolvers<number>()
      redisDel.mockReturnValueOnce(pending.promise)
      const settled = service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })
      expect(jest.getTimerCount()).toBe(1)

      pending.resolve(1)
      await settled
      expect(jest.getTimerCount()).toBe(0)
      expect(redis.pipeline).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('ignores a late Redis rejection after timeout even if the wall clock lags by a millisecond', async () => {
    jest.useFakeTimers({ now: 1_000 })
    try {
      const { service, redis, redisDel } = makeService()
      const pending = Promise.withResolvers<number>()
      redisDel.mockReturnValueOnce(pending.promise)
      const settled = service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })

      jest.setSystemTime(999)
      await jest.advanceTimersByTimeAsync(1_000)
      await settled
      pending.reject(new Error('late Redis failure'))
      // Give unhandled rejections a turn to surface in Jest before the test completes.
      await jest.advanceTimersByTimeAsync(0)
      expect(redisDel).toHaveBeenCalledTimes(1)
      expect(redis.pipeline).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('does not send a fallback pipeline when the multi-key DEL exhausts the deadline', async () => {
    jest.useFakeTimers()
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    try {
      const { service, redisDel, exec } = makeService('silent')
      const settled = service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })

      await jest.advanceTimersByTimeAsync(1_000)
      await settled
      expect(redisDel).toHaveBeenCalledTimes(1)
      expect(exec).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Box lookup cache invalidation'))
    } finally {
      jest.useRealTimers()
      jest.restoreAllMocks()
    }
  })

  it('never logs the bearer token, on success or on failure', async () => {
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    try {
      const { service, exec } = makeService('crossslot')

      void service.invalidateAndWait({
        id: 'box-1',
        organizationId: 'org-1',
        name: 'name-1',
        authToken: 'plaintext-token',
      })
      void service.invalidateAndWait({ authToken: 'plaintext-token' })
      await Promise.resolve()

      exec.mockRejectedValue(new Error('Redis unavailable'))
      void service.invalidateAndWait({
        id: 'box-2',
        organizationId: 'org-1',
        name: 'name-2',
        authToken: 'plaintext-token',
      })
      void service.invalidateAndWait({ authToken: 'plaintext-token' })
      await new Promise((resolve) => setImmediate(resolve))

      for (const log of [...debug.mock.calls, ...warn.mock.calls]) {
        expect(JSON.stringify(log)).not.toContain('plaintext-token')
      }
    } finally {
      jest.restoreAllMocks()
    }
  })

  it('invalidates current and previous ID/name variants in one multi-key DEL', async () => {
    const { service, redisDel, del } = makeService()

    void service.invalidateAndWait({
      id: 'box-1',
      organizationId: 'org-new',
      previousOrganizationId: 'org-old',
      name: 'new-name',
      previousName: 'old-name',
    })
    await Promise.resolve()

    expect(redisDel).toHaveBeenCalledTimes(1)
    const keys = redisDel.mock.calls[0]
    expect(keys).toEqual(
      expect.arrayContaining([
        `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-new', returnDestroyed: false, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-old', returnDestroyed: true, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyById({ returnDestroyed: false, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyByName({ returnDestroyed: true, boxName: 'old-name' })}`,
        `typeorm:${boxLookupCacheKeyByName({ organizationId: 'org-new', returnDestroyed: false, boxName: 'old-name' })}`,
      ]),
    )
    expect(del).not.toHaveBeenCalled()
  })

  it('does nothing when TypeORM caching is disabled', () => {
    const redis = { pipeline: jest.fn() }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: undefined } as any, redis as any)

    void service.invalidateAndWait({ authToken: 'token-1' })

    expect(redis.pipeline).not.toHaveBeenCalled()
  })

  // A connected-but-silent Redis never rejects the pipeline; the internal
  // deadline must answer the invalidation within its window so a post-commit
  // caller (201 responses, checkpoint transitions) is never held hostage, and
  // the missed DEL expires with the cache TTL.
  it('answers the invalidation within the internal deadline when a silent Redis never resolves the pipeline', async () => {
    jest.useFakeTimers()
    try {
      const { service, exec } = makeService()
      exec.mockReturnValue(new Promise(() => undefined))
      const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

      const invalidated = service.invalidateAndWait({ authToken: 'token-1' })
      await jest.advanceTimersByTimeAsync(1_000)
      await invalidated

      expect(warn).toHaveBeenCalledWith(
        'Failed to invalidate box lookup cache for an auth token: Box lookup cache invalidation pipeline timed out',
      )
    } finally {
      jest.useRealTimers()
    }
  })

  // The write-through rides the same deadline: a stalled snapshot pipeline is
  // logged as a failed write-through, the fallback DEL runs bounded, and the
  // lookup-key DEL after it races its own deadline instead of hanging.
  it('bounds the write-through snapshot and the trailing DEL when a silent Redis stalls the pipelines', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis, exec } = makeService('crossslot')
      exec.mockReturnValue(new Promise(() => undefined))
      const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

      const invalidated = service.invalidateAndWait({
        id: 'box-1',
        organizationId: 'org-1',
        name: 'name-1',
        runnerId: 'runner-1',
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        autoResume: true,
        autoStop: 0,
        creationAdmission: BoxCreationAdmission.ADMITTED,
        updatedAt: new Date('2026-12-08T00:00:10Z'),
      })
      await jest.advanceTimersByTimeAsync(1_000)
      expect(warn).toHaveBeenCalledWith(
        expect.stringContaining('Failed to write through exec admission snapshot for box-1'),
      )
      // The fallback DEL of the snapshot key raced the same deadline and
      // resolved through the mock's redis.del.
      expect(redis.del).toHaveBeenCalledWith('box:exec-snapshot:v1:box-1')

      await jest.advanceTimersByTimeAsync(1_000)
      await invalidated

      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Failed to invalidate box lookup cache for box-1'))
    } finally {
      jest.useRealTimers()
    }
  })

  it('warns instead of rejecting when the Redis delete fails', async () => {
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    try {
      const { service, exec } = makeService()
      exec.mockRejectedValue(new Error('Redis unavailable'))

      await expect(service.invalidateAndWait({ authToken: 'token-1' })).resolves.toBeUndefined()
      await new Promise((resolve) => setImmediate(resolve))

      expect(debug).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(`Failed to invalidate box lookup cache for an auth token: Redis unavailable`)
    } finally {
      jest.restoreAllMocks()
    }
  })

  // exec() resolves with one [error, result] tuple per command, so a
  // command-level failure — a replica's READONLY, a NOPERM — rides the tuples
  // while the promise itself succeeds, and must not log as a success.
  it('warns with the failed keys when a del command fails inside the pipeline', async () => {
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    try {
      const { service, exec, del } = makeService('crossslot')
      const readonly = new Error('READONLY You cannot write against a read only replica')
      exec.mockResolvedValue([
        [null, 1],
        [readonly, null],
        [null, 1],
        [null, 1],
        [null, 1],
        [null, 1],
        [null, 1],
        [null, 1],
      ])

      void service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })
      await new Promise((resolve) => setImmediate(resolve))

      const failedKey = `typeorm:${boxLookupCacheKeyByName({ organizationId: 'org-1', returnDestroyed: false, boxName: 'name-1' })}`
      expect(debug).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(
        `Failed to invalidate box lookup cache for box-1: 1 of ${del.mock.calls.length} del commands failed (${failedKey})`,
      )
    } finally {
      jest.restoreAllMocks()
    }
  })

  it('counts a failed auth-token key without naming the token', async () => {
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    try {
      const { service, exec, del } = makeService('crossslot')
      const readonly = new Error('READONLY You cannot write against a read only replica')
      // The token key rides last in the pipeline and is the one that failed.
      exec.mockResolvedValue([...Array.from({ length: 8 }, () => [null, 1] as [null, number]), [readonly, null]])

      void service.invalidateAndWait({
        id: 'box-1',
        organizationId: 'org-1',
        name: 'name-1',
        authToken: 'plaintext-token',
      })
      await new Promise((resolve) => setImmediate(resolve))

      expect(debug).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(
        `Failed to invalidate box lookup cache for box-1: 1 of ${del.mock.calls.length} del commands failed`,
      )
      expect(JSON.stringify(warn.mock.calls)).not.toContain('plaintext-token')
    } finally {
      jest.restoreAllMocks()
    }
  })

  it('logs success only when every del command in the pipeline succeeded', async () => {
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    try {
      const { service, exec } = makeService('crossslot')
      exec.mockResolvedValue(Array.from({ length: 8 }, () => [null, 1] as [null, number]))

      void service.invalidateAndWait({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })
      await new Promise((resolve) => setImmediate(resolve))

      // The CROSSSLOT-mode latch warn is expected noise; what must never
      // happen is a failure warn for this invalidation.
      const failureWarns = warn.mock.calls.filter(([message]) => String(message).includes('Failed to invalidate'))
      expect(failureWarns).toHaveLength(0)
      expect(debug).toHaveBeenCalledWith('Invalidated box lookup cache for box-1')
    } finally {
      jest.restoreAllMocks()
    }
  })
})

describe('BoxLookupCacheInvalidationService orgId cache', () => {
  function makeService() {
    const del = jest.fn()
    const exec = jest.fn().mockResolvedValue([[null, 1]])
    // The multi-key DEL is rejected the way a Redis Cluster would; the latch
    // then falls back to the per-key pipeline these assertions key on.
    const redisDel = jest.fn().mockRejectedValue(new Error("CROSSSLOT Keys in request don't hash to the same slot"))
    const redis = { pipeline: jest.fn(() => ({ del, exec })), del: redisDel }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: {} } as any, redis as any)
    return { service, redis, del, exec }
  }

  it('deletes org-scoped and org-less id/name variants after an ownership change', async () => {
    const { service, del, exec } = makeService()

    service.invalidateOrgId({
      id: 'box-1',
      organizationId: 'org-new',
      previousOrganizationId: 'org-old',
      name: 'new-name',
      previousName: 'old-name',
    })
    await new Promise((resolve) => setImmediate(resolve))

    expect(exec).toHaveBeenCalledTimes(1)
    expect(del).toHaveBeenCalledTimes(9)
    expect(del.mock.calls.map(([key]) => key)).toEqual([
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-new', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-new', boxName: 'new-name' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-new', boxName: 'old-name' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-old', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-old', boxName: 'new-name' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-old', boxName: 'old-name' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'new-name' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'old-name' })}`,
    ])
  })

  it('ignores a blank previous organization instead of deleting keys for it', async () => {
    const { service, del } = makeService()

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'name-1', previousOrganizationId: '   ' })
    await new Promise((resolve) => setImmediate(resolve))

    expect(del.mock.calls.map(([key]) => key)).toEqual([
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-1', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-1', boxName: 'name-1' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'name-1' })}`,
    ])
  })

  it('does nothing when TypeORM caching is disabled', () => {
    const redis = { pipeline: jest.fn() }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: undefined } as any, redis as any)

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })

    expect(redis.pipeline).not.toHaveBeenCalled()
  })
})
