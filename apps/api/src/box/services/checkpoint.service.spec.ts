/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { CheckpointService } from './checkpoint.service'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'

describe('CheckpointService cache projection', () => {
  it.each([false, true])(
    'invalidates with the committed pending state on IPv4-only source (native rules %s)',
    async (native) => {
      const box = new Box('us-east', 'source')
      Object.assign(box, {
        id: 'box-1',
        organizationId: 'org-1',
        runnerId: 'runner-1',
        outboundDenyNet: native ? ['2001:db8::1'] : null,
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
        findOneBy: jest
          .fn()
          .mockResolvedValue({ id: 'runner-1', apiVersion: '2', capabilities: ['extended-outbound'] }),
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
            execute: jest
              .fn()
              .mockResolvedValue({ affected: 1, raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }] }),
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
      if (native) expect(jobs.createJob.mock.calls[0][5].outbound.deny_net).toEqual(['2001:db8::1'])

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
    },
  )

  it.each([
    ['full', BoxState.STARTED, 'Intel Xeon', 'fp-1', 'Intel Xeon', 'fp-1', null],
    ['full', BoxState.STARTED, 'Intel Xeon', 'fp-1', 'Intel Xeon', 'fp-1', ['example.org']],
    ['full', BoxState.STARTED, undefined, undefined, null, null, null],
    ['disk', BoxState.STOPPED, 'Intel Xeon', 'fp-1', null, null, null],
  ] as const)(
    'records sourceCpuModel/sourceCpuFingerprint for %s checkpoints',
    async (kind, state, cpuModel, cpuFingerprint, expectedModel, expectedFingerprint, outboundDenyNet) => {
      const box = new Box('us-east', 'source')
      Object.assign(box, {
        id: 'box-1',
        organizationId: 'org-1',
        runnerId: 'runner-1',
        state,
        desiredState: state,
        outboundDenyNet,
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
        findOneBy: jest.fn().mockResolvedValue({
          id: 'runner-1',
          apiVersion: '2',
          capabilities: outboundDenyNet ? ['memory_checkpoint', 'extended-outbound'] : ['memory_checkpoint'],
          cpuModel,
          cpuFingerprint,
        }),
        countBy: jest.fn().mockResolvedValue(0),
        create: jest.fn((_entity, value) => value),
        insert: jest.fn().mockResolvedValue(undefined),
        save: jest.fn().mockResolvedValue(undefined),
        createQueryBuilder: jest.fn(() => ({
          update: jest.fn().mockReturnThis(),
          set: jest.fn().mockReturnThis(),
          where: jest.fn().mockReturnThis(),
          returning: jest.fn().mockReturnThis(),
          execute: jest.fn().mockResolvedValue({ affected: 1, raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }] }),
        })),
      }
      const service = Object.assign(Object.create(CheckpointService.prototype), {
        dataSource: { transaction: async (callback) => callback(manager) },
        config: {
          get: () => ({ enabled: true, memoryEnabled: true, archivePrefix: 'archive/', maxPerOrganization: 10 }),
        },
        jobs: {
          createJob: jest.fn().mockResolvedValue({ id: 'job-1' }),
          notifyRunner: jest.fn().mockResolvedValue(undefined),
        },
        cache: { invalidateAndWait: jest.fn() },
      }) as CheckpointService

      const checkpoint = await service.create('org-1', 'box-1', undefined, kind)

      expect(checkpoint.sourceCpuModel).toBe(expectedModel)
      expect(checkpoint.sourceCpuFingerprint).toBe(expectedFingerprint)
      expect(checkpoint.environment.outboundDenyNet).toEqual(outboundDenyNet)
    },
  )
})
