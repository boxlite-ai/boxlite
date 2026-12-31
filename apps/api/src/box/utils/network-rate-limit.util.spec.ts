/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import { RunnerAdapterV2 } from '../runner-adapter/runnerAdapter.v2'
import { JobController } from '../controllers/job.controller'
import { JobService } from '../services/job.service'
import { canReceive, MIGRATION_CAPABILITY, restoreRequest } from './runner-migration'
import { VOLUME_MOUNT_OPTIONS_CAPABILITY } from './runner-volume-mount-options'
import {
  claimableNetworkRateLimit,
  effectiveNetworkRateLimit,
  jobRequiresNetworkRateLimit,
  NETWORK_RATE_LIMIT_CAPABILITY,
  networkRateLimitSql,
  runnerNetworkRateLimit,
  supportsNetworkRateLimit,
} from './network-rate-limit.util'
import { Job } from '../entities/job.entity'
import { JobStatus, JobType } from '../dto/job.dto'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxClass } from '../enums/box-class.enum'
import type { Box } from '../entities/box.entity'
import type { BoxMigration } from '../entities/box-migration.entity'
import type { Runner } from '../entities/runner.entity'

const capability = NETWORK_RATE_LIMIT_CAPABILITY

describe('network rate limit on the trusted Runner path', () => {
  it('sends only enabled positive fields, and nothing for an unshaped Box', () => {
    const wire = runnerNetworkRateLimit({
      txKbps: 20_000,
      rxKbps: 0,
      txBurstBytes: 5_242_880,
      maxNewCps: 0,
      cpsBurst: 64,
    })
    expect(wire).toEqual({ txKbps: 20_000, txBurstBytes: 5_242_880, cpsBurst: 64 })
    expect(runnerNetworkRateLimit({ txKbps: 0, txPps: 0 })).toBeUndefined()
    expect(runnerNetworkRateLimit(undefined)).toBeUndefined()
  })

  it('reads the enforced policy from the Box, not its request', () => {
    const stored = {
      requested: { txKbps: 50_000 },
      effective: { txKbps: 20_000, rxKbps: 200_000 },
    }
    expect(effectiveNetworkRateLimit(stored)).toEqual({ txKbps: 20_000, rxKbps: 200_000 })
    expect(effectiveNetworkRateLimit({ requested: { txKbps: 50_000 }, effective: {} })).toBeUndefined()
    expect(effectiveNetworkRateLimit(null)).toBeUndefined()
  })

  it('requires the capability to be declared', () => {
    expect(supportsNetworkRateLimit({ capabilities: [capability] })).toBe(true)
    expect(supportsNetworkRateLimit({ capabilities: ['filestore'] })).toBe(false)
    expect(supportsNetworkRateLimit({ capabilities: null })).toBe(false)
    expect(supportsNetworkRateLimit({ capabilities: undefined })).toBe(false)
  })

  describe('job claiming', () => {
    function job(payload: unknown, status = JobStatus.PENDING): Job {
      const entity = new Job({
        id: 'job-1',
        type: JobType.CREATE_BOX,
        status,
        runnerId: 'runner-1',
      } as never)
      entity.payload = payload === undefined ? 'not json' : JSON.stringify(payload)
      return entity
    }

    it('is claimable only by a Runner that declares the capability', () => {
      const shaped = job({ id: 'box-1', networkRateLimit: { txKbps: 100 } })
      expect(claimableNetworkRateLimit(shaped, [capability])).toBe(true)
      expect(claimableNetworkRateLimit(shaped, [VOLUME_MOUNT_OPTIONS_CAPABILITY])).toBe(false)
      expect(claimableNetworkRateLimit(shaped, [])).toBe(false)
    })

    it('treats a required marker without a policy as a job no old Runner may claim, in memory and in SQL', () => {
      const marked = job({ id: 'box-1', requiresNetworkRateLimit: true })
      expect(jobRequiresNetworkRateLimit(marked.payload)).toBe(true)
      expect(claimableNetworkRateLimit(marked, [])).toBe(false)
      expect(claimableNetworkRateLimit(marked, ['extended-outbound'])).toBe(false)
      expect(claimableNetworkRateLimit(marked, [capability])).toBe(true)
      expect(jobRequiresNetworkRateLimit(JSON.stringify({ requiresNetworkRateLimit: false }))).toBe(false)
    })

    it.each([
      ['no policy', job({ id: 'box-2' })],
      ['a null policy', job({ id: 'box-2', networkRateLimit: null })],
      ['an all-unlimited policy', job({ id: 'box-2', networkRateLimit: { txKbps: 0 } })],
      ['a non-JSON payload', job(undefined)],
    ])('lets any Runner claim a job with %s', (_name, plain) => {
      expect(claimableNetworkRateLimit(plain, [])).toBe(true)
    })

    it('hides a shaped job from a polling or recovering Runner without the capability', async () => {
      const shaped = job({ id: 'box-1', networkRateLimit: { txKbps: 100 } }, JobStatus.IN_PROGRESS)
      const service = {
        findOne: jest.fn().mockResolvedValue(shaped),
        ownsStartup: jest.fn().mockResolvedValue(true),
      }
      const controller = new JobController(service as never)
      await expect(controller.getJob({ runnerId: 'runner-1' } as never, shaped.id)).rejects.toThrow('not found')
      await expect(
        controller.getJob({ runnerId: 'runner-1' } as never, shaped.id, VOLUME_MOUNT_OPTIONS_CAPABILITY),
      ).rejects.toThrow('not found')
      await expect(
        controller.getJob(
          { runnerId: 'runner-1' } as never,
          shaped.id,
          `${VOLUME_MOUNT_OPTIONS_CAPABILITY},${capability}`,
        ),
      ).resolves.toMatchObject({ id: shaped.id })
    })

    it('excludes shaped jobs in SQL when the Runner cannot parse them, and in memory when it declares extended outbound', async () => {
      const findAndCount = jest.fn().mockResolvedValue([[], 0])
      await new JobService({ findAndCount } as never, {} as never, {} as never, {} as never).findJobsForRunner(
        'runner-old',
        JobStatus.IN_PROGRESS,
        1,
        10,
        undefined,
        [],
      )
      const sql = findAndCount.mock.calls[0][0].where.payload.getSql('"payload"')
      expect(sql).toContain(networkRateLimitSql('"payload"'))

      const shaped = job(
        { id: 'box-1', outboundEnabled: true, networkRateLimit: { txKbps: 100 } },
        JobStatus.IN_PROGRESS,
      )
      const plain = job({ id: 'box-2', outboundEnabled: true }, JobStatus.IN_PROGRESS)
      const find = jest.fn().mockResolvedValue([shaped, plain])
      const page = await new JobService({ find } as never, {} as never, {} as never, {} as never).findJobsForRunner(
        'runner-ext-old',
        JobStatus.IN_PROGRESS,
        1,
        10,
        undefined,
        ['extended-outbound'],
      )
      expect(page.items.map((item) => item.id)).toEqual(['job-1'])
      expect(page.total).toBe(1)
    })
  })

  it('refuses to dispatch to a Runner without the capability, and forwards the policy to one that has it', async () => {
    const box = {
      id: 'box-rl-1',
      osUser: 'boxlite',
      cpu: 2,
      gpu: 0,
      mem: 4,
      disk: 10,
      env: {},
      outboundEnabled: true,
      networkRateLimit: { requested: { txKbps: 50_000 }, effective: { txKbps: 20_000, rxKbps: 200_000 } },
    } as unknown as Box
    const createCreateBoxJob = jest.fn().mockResolvedValue({ id: 'job-1', runnerId: 'runner-new' })
    const adapter = (capabilities: string[]) =>
      Object.assign(Object.create(RunnerAdapterV2.prototype), {
        runner: { id: 'runner-1', apiVersion: '2', capabilities },
        config: { get: () => false },
        logger: { debug: jest.fn(), warn: jest.fn(), log: jest.fn(), error: jest.fn() },
        assertFilestoreVolumeSupport: jest.fn().mockResolvedValue(undefined),
        supportsDirectCreate: () => false,
        createCreateBoxJob,
      }) as RunnerAdapterV2

    await expect(adapter(['filestore']).createBox(box, 'alpine:latest')).rejects.toMatchObject({
      status: 400,
      response: { code: 'invalid_argument', message: expect.stringContaining('network-rate-limit') },
    })
    expect(createCreateBoxJob).not.toHaveBeenCalled()
    await adapter([capability]).createBox({ ...box, networkRateLimit: null } as unknown as Box, 'alpine:latest')
    expect(createCreateBoxJob).toHaveBeenLastCalledWith(
      null,
      expect.anything(),
      expect.not.objectContaining({ networkRateLimit: expect.anything(), requiresNetworkRateLimit: expect.anything() }),
      false,
      false,
    )

    await adapter([capability]).createBox(box, 'alpine:latest')
    expect(createCreateBoxJob).toHaveBeenCalledWith(
      null,
      box,
      expect.objectContaining({
        requiresNetworkRateLimit: true,
        networkRateLimit: { txKbps: 20_000, rxKbps: 200_000 },
      }),
      false,
      false,
    )
  })

  it('does not migrate a shaped Box to a Runner without the capability', () => {
    const shaped = {
      id: 'box-1',
      runnerId: 'runner-src',
      region: 'us',
      class: 'small',
      cpu: 2,
      mem: 4,
      disk: 10,
      gpu: 0,
      privileged: false,
      outboundEnabled: true,
      networkRateLimit: { requested: {}, effective: { txKbps: 20_000 } },
    } as unknown as Box
    const target = {
      id: 'runner-dst',
      apiVersion: '2',
      state: RunnerState.READY,
      region: 'us',
      class: BoxClass.SMALL,
      supportsPrivileged: true,
      unschedulable: false,
      draining: false,
      cpu: 8,
      memoryGiB: 16,
      diskGiB: 100,
      gpu: 0,
    }
    const legacyTarget = { ...target, capabilities: [MIGRATION_CAPABILITY] } as unknown as Runner
    expect(canReceive(shaped, legacyTarget)).toBe(false)
    expect(canReceive(shaped, { ...legacyTarget, capabilities: [MIGRATION_CAPABILITY, capability] })).toBe(true)
    expect(canReceive({ ...shaped, networkRateLimit: null } as unknown as Box, legacyTarget)).toBe(true)
  })

  it('flags every job that carries a policy so the Runner can tell a lost policy from an unshaped job', () => {
    const migration = {
      boxId: 'box-1',
      operationId: '00000000-0000-0000-0000-000000000001',
      targetSequence: 1,
    } as unknown as BoxMigration
    const shaped = {
      id: 'box-1',
      networkRateLimit: {
        requested: { txKbps: 50_000 },
        effective: {
          txKbps: 20_000,
          rxKbps: 200_000,
          txBurstBytes: 5_242_880,
          txPps: 15_000,
          maxNewCps: 100,
          cpsBurst: 64,
        },
      },
    } as unknown as Box
    expect(restoreRequest(migration, shaped)).toMatchObject({
      requiresNetworkRateLimit: true,
      networkRateLimit: {
        txKbps: 20_000,
        rxKbps: 200_000,
        txBurstBytes: 5_242_880,
        txPps: 15_000,
        maxNewCps: 100,
        cpsBurst: 64,
      },
    })
    expect(restoreRequest(migration, { ...shaped, networkRateLimit: null } as unknown as Box)).not.toHaveProperty(
      'requiresNetworkRateLimit',
    )
  })
})
