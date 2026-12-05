/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { boxOrgIdCacheKeyById } from '../utils/box-lookup-cache.util'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'

describe('BoxLookupCacheInvalidationService organization cache', () => {
  function makeService() {
    const remove = jest.fn().mockResolvedValue(undefined)
    const del = jest.fn().mockResolvedValue(1)
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: { remove } } as any, { del } as any)
    return { service, remove, del }
  }

  it('coalesces loads, reuses positive results, and expires them after 120 seconds', async () => {
    const { service } = makeService()
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    const loader = jest.fn().mockResolvedValue('org-1')
    const key = boxOrgIdCacheKeyById({ id: 'box-1', organizationId: 'org-1' })
    try {
      await expect(
        Promise.all([service.getOrganizationId(key, loader), service.getOrganizationId(key, loader)]),
      ).resolves.toEqual(['org-1', 'org-1'])
      await expect(service.getOrganizationId(key, loader)).resolves.toBe('org-1')
      expect(loader).toHaveBeenCalledTimes(1)

      now.mockReturnValue(121_000)
      await expect(service.getOrganizationId(key, loader)).resolves.toBe('org-1')
      expect(loader).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('does not cache missing boxes', async () => {
    const { service } = makeService()
    const loader = jest.fn().mockResolvedValue(null)
    const key = boxOrgIdCacheKeyById({ id: 'missing' })

    await expect(service.getOrganizationId(key, loader)).resolves.toBeNull()
    await expect(service.getOrganizationId(key, loader)).resolves.toBeNull()
    expect(loader).toHaveBeenCalledTimes(2)
  })

  it('invalidates local and shared ID and name variants with one multi-key DEL', async () => {
    const { service, remove, del } = makeService()
    const key = boxOrgIdCacheKeyById({ id: 'box-1', organizationId: 'org-1' })
    await service.getOrganizationId(key, async () => 'org-1')

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'old-name' })
    const loader = jest.fn().mockResolvedValue('org-1')
    await service.getOrganizationId(key, loader)

    expect(loader).toHaveBeenCalledTimes(1)
    expect(del).toHaveBeenCalledTimes(1)
    expect(del.mock.calls[0]).toEqual(expect.arrayContaining([`typeorm:${key}`]))
    expect(remove).not.toHaveBeenCalled()
  })
})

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
      del: jest.fn(),
      eval: jest.fn(),
      exec: jest.fn().mockResolvedValue([]),
    }
    pipeline.del.mockReturnValue(pipeline)
    pipeline.eval.mockReturnValue(pipeline)
    const get = jest.fn()
    const del = jest.fn().mockResolvedValue(1)
    const service = new BoxLookupCacheInvalidationService(
      { queryResultCache: {} } as any,
      { pipeline: () => pipeline, get, del } as any,
    )
    return { service, pipeline, get, del }
  }

  it('writes the latest projection in the same pipeline as lookup invalidation', async () => {
    const { service, pipeline } = makeSnapshotService()
    await service.invalidate({ ...snapshot(), updatedAt: new Date(snapshot().updatedAt) })

    expect(pipeline.del).toHaveBeenCalledTimes(1)
    expect(pipeline.eval).toHaveBeenCalledTimes(1)
    const [script, keyCount, key, raw, ttl] = pipeline.eval.mock.calls[0]
    expect(script).toContain('existing.updatedAt > incoming.updatedAt')
    expect(script).toContain('not existingReady and incomingReady')
    expect(keyCount).toBe(1)
    expect(key).toBe('box:exec-snapshot:v1:box-1')
    expect(JSON.parse(raw)).toEqual(snapshot())
    expect(ttl).toBe(10_000)
    expect(pipeline.exec).toHaveBeenCalledTimes(1)
  })

  it.each(['rejected', 'command-error'])('deletes an old snapshot on pipeline %s', async (failure) => {
    const { service, pipeline, del } = makeSnapshotService()
    if (failure === 'rejected') pipeline.exec.mockRejectedValue(new Error('Redis unavailable'))
    else
      pipeline.exec.mockResolvedValue([
        [null, 1],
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
