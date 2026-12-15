/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { boxApiFailure } from '../../../test/http-failure'
import { CheckpointService } from './checkpoint.service'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { CheckpointRecoverService } from './checkpoint-recover.service'
import { Organization } from '../../organization/entities/organization.entity'

describe('CheckpointService cache projection', () => {
  it('invalidates with the committed pending state', async () => {
    const box = new Box('us-east', 'source')
    Object.assign(box, {
      id: 'box-1',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      pending: false,
      volumes: [],
      secrets: [],
    })
    const manager = {
      query: jest.fn().mockResolvedValue(undefined),
      exists: jest.fn().mockResolvedValue(false),
      findOne: jest.fn(async (entity) => {
        if (entity === Box) return box
        if (entity === BoxCheckpointState) return { boxId: box.id, activeJobId: null }
        return null
      }),
      findOneBy: jest.fn().mockResolvedValue({ id: 'runner-1' }),
      countBy: jest.fn().mockResolvedValue(0),
      create: jest.fn((_entity, value) => value),
      insert: jest.fn().mockResolvedValue(undefined),
      save: jest.fn().mockResolvedValue(undefined),
      update: jest.fn().mockResolvedValue(undefined),
      createQueryBuilder: jest.fn(() => {
        const builder = {
          update: jest.fn().mockReturnThis(),
          set: jest.fn().mockReturnThis(),
          where: jest.fn().mockReturnThis(),
          returning: jest.fn().mockReturnThis(),
          execute: jest.fn().mockResolvedValue({ affected: 1, raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }] }),
        }
        return builder
      }),
    }
    const cache = { invalidateAndWait: jest.fn() }
    const jobs = {
      createJob: jest.fn().mockResolvedValue({ id: 'job-1' }),
      notifyRunner: jest.fn().mockResolvedValue(undefined),
    }
    const service = Object.assign(Object.create(CheckpointService.prototype), {
      dataSource: { transaction: async (callback) => callback(manager) },
      config: {
        get: () => ({ enabled: true, archivePrefix: 'archive/', maxPerOrganization: 10 }),
      },
      jobs,
      cache,
    }) as CheckpointService

    await service.create('org-1', 'box-1')

    expect(cache.invalidateAndWait).toHaveBeenCalledTimes(1)
    expect(cache.invalidateAndWait).toHaveBeenCalledWith({
      id: box.id,
      organizationId: box.organizationId,
      name: box.name,
      runnerId: box.runnerId,
      state: box.state,
      desiredState: box.desiredState,
      pending: true,
      autoResume: box.autoResume,
      autoStop: box.autoStop,
      creationAdmission: box.creationAdmission,
      updatedAt: expect.any(Date),
    })
    // The snapshot must land before the runner is notified: a notification
    // failure must not leave the committed pending state unwritten.
    expect(cache.invalidateAndWait.mock.invocationCallOrder[0]).toBeLessThan(
      jobs.notifyRunner.mock.invocationCallOrder[0],
    )
    expect(box.pending).toBe(true)
    // The write-through carries the DB-monotonic stamp returned by the committed
    // update, not a client-side clock.
    const builder = manager.createQueryBuilder.mock.results[0].value
    expect(builder.set).toHaveBeenCalledWith({ pending: true, updatedAt: expect.any(Function) })
    expect(String(builder.set.mock.calls[0][0].updatedAt())).toContain('clock_timestamp()')
    expect(cache.invalidateAndWait.mock.calls[0][0].updatedAt).toEqual(new Date('2026-12-09T00:00:00Z'))
  })
})

it.each([
  ['selected an incompatible Runner', { path: 'archive' }, 503, 'upstream_unavailable'],
  ['could not find the ready checkpoint archive', null, 500, 'internal'],
])('%s during checkpoint recovery', async (_name, archive, status, code) => {
  const checkpoint = { id: 'cp-1', state: 'ready', archive, environment: { image: 'alpine', cpu: 1, mem: 1, disk: 1 } }
  const service = new CheckpointRecoverService(
    { assertEnabled: jest.fn(), get: jest.fn().mockResolvedValue(checkpoint) } as never,
    {} as never,
    { assertOrganizationIsNotSuspended: jest.fn() } as never,
    { resolve: jest.fn().mockResolvedValue({ maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }) } as never,
    { assert: jest.fn().mockResolvedValue(undefined) } as never,
    {} as never,
    { getRandomAvailableRunner: jest.fn().mockResolvedValue({ apiVersion: '0' }) } as never,
    {} as never,
  )

  const creation = service.createBox({ id: 'org-1' } as Organization, 'cp-1', undefined, undefined)
  expect(await boxApiFailure(creation)).toMatchObject({ status, response: { code } })
})
