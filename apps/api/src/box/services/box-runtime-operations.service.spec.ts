/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, ConflictException, NotFoundException, NotImplementedException } from '@nestjs/common'
import { BoxRuntimeOperationsService } from './box-runtime-operations.service'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { RunnerState } from '../enums/runner-state.enum'
import { BOX_RESIZE_CAPABILITY, RUNTIME_MOUNTS_CAPABILITY } from '../utils/runner-box-operations'
import { Box } from '../entities/box.entity'
import { Organization } from '../../organization/entities/organization.entity'
import { VolumeState } from '../enums/volume-state.enum'
import { Job } from '../entities/job.entity'

function makeBox(overrides: Partial<Box> = {}): Box {
  const box = new Box('us', 'demo')
  box.id = 'box-1'
  box.organizationId = 'org-1'
  box.runnerId = 'runner-1'
  box.state = BoxState.STARTED
  box.desiredState = BoxDesiredState.STARTED
  box.pending = false
  box.creationAdmission = BoxCreationAdmission.ADMITTED
  box.cpu = 2
  box.mem = 2
  box.memoryMib = 2048
  box.disk = 10
  box.volumes = []
  box.updatedAt = new Date('2026-01-01T00:00:00Z')
  Object.assign(box, overrides)
  return box
}

function createFixture(box: Box, runnerCaps: string[] = [BOX_RESIZE_CAPABILITY, RUNTIME_MOUNTS_CAPABILITY]) {
  const createdJobs: Array<{ type: JobType; payload: any }> = []
  const qbExecute = jest.fn().mockResolvedValue({ raw: [{ updatedAt: new Date('2026-01-01T00:00:01Z') }] })
  const manager = {
    findOne: jest.fn().mockResolvedValue(box),
    findOneBy: jest.fn().mockResolvedValue({
      id: box.runnerId,
      state: RunnerState.READY,
      apiVersion: '2',
      draining: false,
      capabilities: runnerCaps,
    }),
    exists: jest.fn().mockResolvedValue(false),
    createQueryBuilder: jest.fn().mockReturnValue({
      update: jest.fn().mockReturnThis(),
      set: jest.fn().mockReturnThis(),
      where: jest.fn().mockReturnThis(),
      returning: jest.fn().mockReturnThis(),
      execute: qbExecute,
    }),
  }
  const dataSource = {
    transaction: jest.fn((cb: (m: typeof manager) => Promise<any>) => cb(manager)),
  }
  const boxService = {
    findOneByIdOrName: jest.fn().mockResolvedValue(box),
    assertCommerciallyAdmitted: jest.fn(),
  }
  const completedJob = new Job({
    id: 'job-1',
    type: JobType.RESIZE_BOX,
    status: JobStatus.COMPLETED,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: box.id,
  })
  const jobService = {
    createJob: jest.fn().mockImplementation(async (_m, type, _r, _rt, _rid, payload) => {
      createdJobs.push({ type, payload })
      completedJob.type = type
      return completedJob
    }),
    notifyRunner: jest.fn().mockResolvedValue(undefined),
    waitJobCompletion: jest.fn().mockResolvedValue(completedJob),
  }
  const volumeService = {
    validateVolumes: jest.fn().mockResolvedValue(
      new Map([
        [
          'my-vol',
          {
            id: 'vol-uuid-1',
            name: 'my-vol',
            state: VolumeState.READY,
          },
        ],
      ]),
    ),
  }
  const filestoreInstanceResolver = {
    resolve: jest.fn(),
  }
  const organizationService = {
    assertOrganizationIsNotSuspended: jest.fn(),
  }
  const organizationBoxLimits = {
    resolve: jest.fn().mockResolvedValue({ maxCpuPerBox: 8, maxMemoryPerBox: 16, maxDiskPerBox: 100 }),
  }
  const lookupCache = {
    invalidateAndWait: jest.fn().mockResolvedValue(undefined),
  }

  const service = new BoxRuntimeOperationsService(
    dataSource as never,
    boxService as never,
    jobService as never,
    volumeService as never,
    filestoreInstanceResolver as never,
    organizationService as never,
    organizationBoxLimits as never,
    lookupCache as never,
  )

  const org = { id: 'org-1' } as Organization
  return { service, org, manager, jobService, volumeService, completedJob, createdJobs, lookupCache }
}

describe('BoxRuntimeOperationsService', () => {
  it('returns current box resources without creating a job on empty resize', async () => {
    const { service, org, jobService } = createFixture(makeBox())
    const res = await service.resizeBox('box-1', org, {})
    expect(res).toEqual({ disk_size_gb: 10, cpus: 2, memory_mib: 2048 })
    expect(jobService.createJob).not.toHaveBeenCalled()
  })

  it('rejects disk shrink before creating a job', async () => {
    const { service, org, jobService } = createFixture(makeBox({ disk: 20 }))
    await expect(service.resizeBox('box-1', org, { disk_size_gb: 10 })).rejects.toBeInstanceOf(BadRequestException)
    expect(jobService.createJob).not.toHaveBeenCalled()
  })

  it('enqueues RESIZE_BOX and returns runner result metadata', async () => {
    const { service, org, completedJob, createdJobs, lookupCache } = createFixture(makeBox())
    completedJob.resultMetadata = JSON.stringify({
      cpus: 4,
      memory_mib: 4096,
      disk_size_gb: 20,
    })

    const res = await service.resizeBox('box-1', org, { cpus: 4, memory_mib: 4096, disk_size_gb: 20 })
    expect(createdJobs).toEqual([
      {
        type: JobType.RESIZE_BOX,
        payload: { cpus: 4, memoryMib: 4096, diskSizeGb: 20 },
      },
    ])
    expect(lookupCache.invalidateAndWait).toHaveBeenCalledWith(expect.objectContaining({ pending: true }))
    expect(res).toEqual({ disk_size_gb: 20, cpus: 4, memory_mib: 4096 })
  })

  it('returns 501 when runner lacks box-resize capability', async () => {
    const { service, org } = createFixture(makeBox(), [])
    await expect(service.resizeBox('box-1', org, { cpus: 4 })).rejects.toBeInstanceOf(NotImplementedException)
  })

  it('rejects host source on cloud addMount', async () => {
    const { service, org } = createFixture(makeBox())
    await expect(service.addMount('box-1', org, { source: '/host', target: '/data' })).rejects.toBeInstanceOf(
      BadRequestException,
    )
  })

  it('enqueues MOUNT_VOLUME with canonical volume id and subpath', async () => {
    const { service, org, completedJob, createdJobs } = createFixture(makeBox())
    completedJob.resultMetadata = JSON.stringify({ state: 'mounted' })

    const info = await service.addMount('box-1', org, {
      managed_volume: 'my-vol',
      target: '/mnt/data/',
      sub_path: 'team/app',
      read_only: true,
    })
    expect(createdJobs).toEqual([
      {
        type: JobType.MOUNT_VOLUME,
        payload: {
          volumeId: 'vol-uuid-1',
          mountPath: '/mnt/data',
          subpath: 'team/app',
          readOnly: true,
        },
      },
    ])
    expect(info).toEqual({
      source: '',
      managed_volume: 'vol-uuid-1',
      sub_path: 'team/app',
      target: '/mnt/data',
      read_only: true,
      state: 'mounted',
    })
  })

  it('rejects duplicate target on addMount with 409', async () => {
    const { service, org } = createFixture(makeBox({ volumes: [{ volumeId: 'vol-1', mountPath: '/mnt/data' }] }))
    await expect(
      service.addMount('box-1', org, { managed_volume: 'my-vol', target: '/mnt/data' }),
    ).rejects.toBeInstanceOf(ConflictException)
  })

  it('lists, gets, and removes mounts cleanly', async () => {
    const box = makeBox({
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      volumes: [{ volumeId: 'vol-uuid-1', mountPath: '/mnt/data', readOnly: true }],
    })
    const { service, org, createdJobs } = createFixture(box)
    expect(await service.listMounts('box-1', 'org-1')).toEqual([
      { source: '', managed_volume: 'vol-uuid-1', target: '/mnt/data', read_only: true, state: 'configured' },
    ])
    expect(await service.getMount('box-1', 'org-1', '/mnt/data')).toEqual({
      source: '',
      managed_volume: 'vol-uuid-1',
      target: '/mnt/data',
      read_only: true,
      state: 'configured',
    })
    await expect(service.getMount('box-1', 'org-1', '/missing')).rejects.toBeInstanceOf(NotFoundException)

    await service.removeMount('box-1', org, '/mnt/data')
    expect(createdJobs).toEqual([
      {
        type: JobType.UNMOUNT_VOLUME,
        payload: { mountPath: '/mnt/data', volumeId: 'vol-uuid-1' },
      },
    ])
  })
})
