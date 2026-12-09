/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { boxLookupCacheKeyByAuthToken, boxLookupCacheKeyById, boxLookupCacheKeyByName } from '../utils/box-lookup-cache.util'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'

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
    updatedAt: Date.parse('2026-12-05T00:00:00Z'),
    ...overrides,
  })

  function makeSnapshotService() {
    const pipeline = {
      eval: jest.fn(),
      exec: jest.fn().mockResolvedValue([]),
    }
    pipeline.eval.mockReturnValue(pipeline)
    const get = jest.fn()
    const del = jest.fn().mockResolvedValue(1)
    const remove = jest.fn().mockResolvedValue(undefined)
    const service = new BoxLookupCacheInvalidationService(
      { queryResultCache: { remove } } as any,
      { pipeline: () => pipeline, get, del } as any,
    )
    return { service, pipeline, get, del, remove }
  }

  it('writes the exec snapshot through and invalidates the lookup cache ids', async () => {
    const { service, pipeline, remove } = makeSnapshotService()
    await service.invalidate({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(pipeline.eval).toHaveBeenCalledTimes(1)
    const [script, keyCount, key, wmKey, raw, ttl, wmTtl] = pipeline.eval.mock.calls[0]
    expect(script).toContain('existing.updatedAt > incoming.updatedAt')
    expect(script).toContain('not existingReady')
    // The ordering fence (watermark) must outlive the projection: the guard
    // reads KEYS[2] whenever the projection is missing or unparseable.
    expect(script).toContain('redis.call(\'GET\', KEYS[2])')
    expect(script).toContain("redis.call('SET', KEYS[2], tostring(incoming.updatedAt)")
    expect(keyCount).toBe(2)
    expect(key).toBe('box:exec-snapshot:v1:box-1')
    expect(wmKey).toBe('box:exec-snapshot-wm:v1:box-1')
    expect(JSON.parse(raw)).toEqual(snapshot())
    expect(ttl).toBe(10_000)
    expect(wmTtl).toBe(3_600_000)
    expect(pipeline.exec).toHaveBeenCalledTimes(1)
    expect(remove).toHaveBeenCalledWith(
      expect.arrayContaining([
        boxLookupCacheKeyById({ organizationId: 'org-1', returnDestroyed: false, id: 'box-1' }),
        boxLookupCacheKeyByName({ organizationId: 'org-1', returnDestroyed: false, boxName: 'my-box' }),
      ]),
    )
  })

  it('invalidates only the authToken lookup key through invalidateAuthToken', async () => {
    const { service, pipeline, remove } = makeSnapshotService()

    service.invalidateAuthToken('token-1')

    expect(pipeline.eval).not.toHaveBeenCalled()
    expect(remove).toHaveBeenCalledWith([boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })])
  })

  it('logs a fallback DEL failure instead of swallowing it', async () => {
    const { service, pipeline, del } = makeSnapshotService()
    pipeline.exec.mockRejectedValue(new Error('Redis unavailable'))
    del.mockRejectedValue(new Error('connection gone'))
    const warn = jest.spyOn((service as unknown as { logger: { warn: jest.Mock } }).logger, 'warn')

    await service.invalidate({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(warn).toHaveBeenCalledWith(expect.stringContaining('Fallback DEL of exec admission snapshot'))
  })

  it.each(['rejected', 'command-error'])('deletes an old snapshot on pipeline %s', async (failure) => {
    const { service, pipeline, del } = makeSnapshotService()
    if (failure === 'rejected') pipeline.exec.mockRejectedValue(new Error('Redis unavailable'))
    else
      pipeline.exec.mockResolvedValue([
        [new Error('invalid script'), null],
      ])

    await service.invalidate({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(del).toHaveBeenCalledWith('box:exec-snapshot:v1:box-1')
  })

  it('returns a ready snapshot for the same organization', async () => {
    const { service, get } = makeSnapshotService()
    get.mockResolvedValue(JSON.stringify(snapshot()))

    await expect(service.getStartedExecSnapshot('box-1', 'org-1')).resolves.toEqual(snapshot())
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
