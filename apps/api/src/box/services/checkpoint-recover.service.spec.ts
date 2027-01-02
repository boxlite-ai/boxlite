/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ServiceUnavailableException } from '@nestjs/common'
import { CheckpointRecoverService } from './checkpoint-recover.service'
import { Checkpoint } from '../entities/checkpoint.entity'
import { Runner } from '../entities/runner.entity'
import { BoxClass } from '../enums/box-class.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { Organization } from '../../organization/entities/organization.entity'

describe('CheckpointRecoverService CPU fingerprint matching', () => {
  const organization = { id: 'org-1' } as Organization

  function makeCheckpoint(overrides: Partial<Checkpoint> = {}): Checkpoint {
    return {
      id: 'cp-1',
      organizationId: 'org-1',
      kind: 'full',
      state: 'ready',
      sourceCpuModel: 'Intel Xeon',
      sourceCpuFingerprint: 'fp-intel',
      archive: { checkpointId: 'cp-1', arcPath: 'archive/cp-1' },
      environment: {
        image: 'ghcr.io/example/app:latest',
        region: 'us-east',
        class: BoxClass.SMALL,
        privileged: false,
        cpu: 2,
        mem: 4,
        memoryMib: 4096,
        disk: 10,
        gpu: 0,
      },
      ...overrides,
    } as Checkpoint
  }

  function makeRunner(overrides: Partial<Runner> = {}): Runner {
    return {
      id: 'runner-1',
      state: RunnerState.READY,
      apiVersion: '2',
      draining: false,
      unschedulable: false,
      capabilities: ['memory_checkpoint'],
      cpuModel: 'Intel Xeon',
      cpuFingerprint: 'fp-intel',
      region: 'us-east',
      class: BoxClass.SMALL,
      supportsPrivileged: true,
      cpu: 16,
      memoryGiB: 64,
      diskGiB: 200,
      gpu: 0,
      ...overrides,
    } as Runner
  }

  function makeHarness(checkpoint: Checkpoint, selectedRunner: Runner, lockedRunner: Runner = selectedRunner) {
    const manager = {
      findOne: jest.fn(async (entity: unknown) => {
        if (entity === Checkpoint) return checkpoint
        if (entity === Runner) return lockedRunner
        return null
      }),
      create: jest.fn((_entity: unknown, value: unknown) => value),
      save: jest.fn(async (_entity: unknown, value: unknown) => value),
    }
    const boxes = {
      insert: jest.fn(async (box, _limit, _unused, beforeInsert, afterInsert) => {
        await beforeInsert(manager)
        await afterInsert(manager)
        return box
      }),
    }
    const runners = {
      getRandomAvailableRunner: jest.fn().mockResolvedValue(selectedRunner),
    }
    const jobs = {
      createJob: jest.fn().mockResolvedValue({ id: 'job-1', runnerId: selectedRunner.id }),
      notifyRunner: jest.fn().mockResolvedValue(undefined),
    }
    const service = new CheckpointRecoverService(
      {
        assertEnabled: jest.fn(),
        assertMemoryEnabled: jest.fn(),
        get: jest.fn().mockResolvedValue(checkpoint),
      } as any,
      jobs as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      { resolve: jest.fn().mockResolvedValue({ maxCpuPerBox: 16, maxMemoryPerBox: 64, maxDiskPerBox: 100 }) } as any,
      { assert: jest.fn().mockResolvedValue(undefined) } as any,
      boxes as any,
      runners as any,
      { emitAsync: jest.fn().mockResolvedValue([]) } as any,
      { get: jest.fn() } as any,
    )
    return { service, runners, boxes, jobs }
  }

  it('requests matching requiredCpuFingerprint and admits a matching runner for full checkpoints', async () => {
    const checkpoint = makeCheckpoint()
    const runner = makeRunner()
    const { service, runners, jobs } = makeHarness(checkpoint, runner)

    await service.createBox(organization, checkpoint.id, 'restored', undefined)

    expect(runners.getRandomAvailableRunner).toHaveBeenCalledWith({
      regions: ['us-east'],
      boxClass: BoxClass.SMALL,
      requiresPrivileged: false,
      requiredCapability: 'memory_checkpoint',
      requiredCpuFingerprint: 'fp-intel',
    })
    expect(jobs.notifyRunner).toHaveBeenCalledWith(runner.id, 'job-1')
  })

  it('restores an extended full checkpoint only while the runner retains both capabilities', async () => {
    const checkpoint = makeCheckpoint()
    checkpoint.environment.outboundDenyNet = ['example.org']
    const runner = makeRunner({ capabilities: ['memory_checkpoint', 'extended-outbound'] })
    const { service, jobs } = makeHarness(checkpoint, runner)
    await service.createBox(organization, checkpoint.id, 'restored', undefined)
    expect(jobs.notifyRunner).toHaveBeenCalledWith(runner.id, 'job-1')
    for (const capabilities of [['memory_checkpoint'], ['extended-outbound']]) {
      const drifted = makeHarness(checkpoint, runner, makeRunner({ capabilities }))
      await expect(drifted.service.createBox(organization, checkpoint.id, 'restored', undefined)).rejects.toMatchObject(
        {
          status: 503,
        },
      )
      expect(drifted.jobs.createJob).not.toHaveBeenCalled()
    }
  })

  it('rejects a runner with a mismatched cpuFingerprint inside the transaction', async () => {
    const checkpoint = makeCheckpoint({ sourceCpuFingerprint: 'fp-intel' })
    const selected = makeRunner({ cpuFingerprint: 'fp-intel' })
    const drifted = makeRunner({ cpuFingerprint: 'fp-amd' })
    const { service, jobs } = makeHarness(checkpoint, selected, drifted)

    await expect(service.createBox(organization, checkpoint.id, 'restored', undefined)).rejects.toMatchObject({
      status: 503,
      response: { code: 'upstream_unavailable' },
    })
    expect(jobs.createJob).not.toHaveBeenCalled()
  })

  it('fails closed when a full checkpoint requires a fingerprint and the runner reports null', async () => {
    const checkpoint = makeCheckpoint({ sourceCpuFingerprint: 'fp-intel' })
    const selected = makeRunner({ cpuFingerprint: 'fp-intel' })
    const legacyRunner = makeRunner({ cpuFingerprint: null })
    const { service, jobs } = makeHarness(checkpoint, selected, legacyRunner)

    await expect(service.createBox(organization, checkpoint.id, 'restored', undefined)).rejects.toBeInstanceOf(
      ServiceUnavailableException,
    )
    expect(jobs.createJob).not.toHaveBeenCalled()
  })

  it('keeps legacy full checkpoints without sourceCpuFingerprint recoverable on memory-capable runners', async () => {
    const checkpoint = makeCheckpoint({ sourceCpuFingerprint: null, sourceCpuModel: null })
    const runner = makeRunner({ cpuFingerprint: null })
    const { service, runners, jobs } = makeHarness(checkpoint, runner)

    await service.createBox(organization, checkpoint.id, 'restored-legacy', undefined)

    expect(runners.getRandomAvailableRunner).toHaveBeenCalledWith({
      regions: ['us-east'],
      boxClass: BoxClass.SMALL,
      requiresPrivileged: false,
      requiredCapability: 'memory_checkpoint',
    })
    expect(runners.getRandomAvailableRunner.mock.calls[0][0]).not.toHaveProperty('requiredCpuFingerprint')
    expect(jobs.notifyRunner).toHaveBeenCalledWith(runner.id, 'job-1')
  })

  it('applies no capability or CPU constraint when restoring a disk checkpoint', async () => {
    const checkpoint = makeCheckpoint({ kind: 'disk', sourceCpuFingerprint: 'fp-intel' })
    const runner = makeRunner({ capabilities: [], cpuFingerprint: null })
    const { service, runners, jobs } = makeHarness(checkpoint, runner)

    await service.createBox(organization, checkpoint.id, 'restored-disk', undefined)

    expect(runners.getRandomAvailableRunner).toHaveBeenCalledWith({
      regions: ['us-east'],
      boxClass: BoxClass.SMALL,
      requiresPrivileged: false,
    })
    expect(jobs.notifyRunner).toHaveBeenCalledWith(runner.id, 'job-1')
  })
})
