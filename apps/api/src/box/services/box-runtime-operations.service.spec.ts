/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, ConflictException, NotImplementedException } from '@nestjs/common'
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
  const box = Object.assign(new Box('us', 'demo'), {
    id: 'box-1',
    organizationId: 'org-1',
    runnerId: 'runner-1',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    pending: false,
    creationAdmission: BoxCreationAdmission.ADMITTED,
    cpu: 2,
    mem: 2,
    memoryMib: 2048,
    disk: 10,
    volumes: [],
  })
  return Object.assign(box, overrides)
}

function createFixture(box: Box, runnerCaps = [BOX_RESIZE_CAPABILITY, RUNTIME_MOUNTS_CAPABILITY]) {
  const createdJobs: Array<{ type: JobType; payload: any }> = []
  const qb = {
    update: jest.fn().mockReturnThis(),
    set: jest.fn().mockReturnThis(),
    where: jest.fn().mockReturnThis(),
    execute: jest.fn().mockResolvedValue({}),
  }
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
    createQueryBuilder: jest.fn().mockReturnValue(qb),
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
    createJob: jest.fn(async (_m, type, _r, _rt, _rid, payload) => {
      createdJobs.push({ type, payload })
      completedJob.type = type
      return completedJob
    }),
    notifyRunner: jest.fn().mockResolvedValue(undefined),
    waitJobCompletion: jest.fn().mockResolvedValue(completedJob),
  }
  const service = new BoxRuntimeOperationsService(
    { transaction: jest.fn((cb: (m: typeof manager) => Promise<any>) => cb(manager)) } as never,
    { findOneByIdOrName: jest.fn().mockResolvedValue(box), assertCommerciallyAdmitted: jest.fn() } as never,
    jobService as never,
    {
      validateVolumes: jest
        .fn()
        .mockResolvedValue(new Map([['my-vol', { id: 'vol-uuid-1', name: 'my-vol', state: VolumeState.READY }]])),
    } as never,
    { resolve: jest.fn() } as never,
    { assertOrganizationIsNotSuspended: jest.fn() } as never,
    { resolve: jest.fn().mockResolvedValue({ maxCpuPerBox: 8, maxMemoryPerBox: 16, maxDiskPerBox: 100 }) } as never,
  )
  return { service, org: { id: 'org-1' } as Organization, jobService, completedJob, createdJobs }
}

describe('BoxRuntimeOperationsService', () => {
  it('handles empty query, rejects disk shrink, and enqueues RESIZE_BOX', async () => {
    const { service, org, jobService, completedJob, createdJobs } = createFixture(makeBox({ disk: 20 }))
    expect(await service.resizeBox('box-1', org, {})).toEqual({ disk_size_gb: 20, cpus: 2, memory_mib: 2048 })
    await expect(service.resizeBox('box-1', org, { disk_size_gb: 10 })).rejects.toBeInstanceOf(BadRequestException)
    expect(jobService.createJob).not.toHaveBeenCalled()

    completedJob.resultMetadata = JSON.stringify({ cpus: 4, memory_mib: 4096, disk_size_gb: 30 })
    const res = await service.resizeBox('box-1', org, { cpus: 4, memory_mib: 4096, disk_size_gb: 30 })
    expect(createdJobs).toEqual([{ type: JobType.RESIZE_BOX, payload: { cpus: 4, memoryMib: 4096, diskSizeGb: 30 } }])
    expect(res).toEqual({ disk_size_gb: 30, cpus: 4, memory_mib: 4096 })
  })

  it('returns 501 when runner lacks box-resize capability', async () => {
    const { service, org } = createFixture(makeBox(), [])
    await expect(service.resizeBox('box-1', org, { cpus: 4 })).rejects.toBeInstanceOf(NotImplementedException)
  })

  it('validates and enqueues MOUNT_VOLUME, rejecting host source and duplicate target', async () => {
    const { service, org, completedJob, createdJobs } = createFixture(makeBox())
    await expect(service.addMount('box-1', org, { source: '/host', target: '/data' })).rejects.toBeInstanceOf(
      BadRequestException,
    )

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
        payload: { volumeId: 'vol-uuid-1', mountPath: '/mnt/data', subpath: 'team/app', readOnly: true },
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

    const dup = createFixture(makeBox({ volumes: [{ volumeId: 'vol-1', mountPath: '/mnt/data' }] }))
    await expect(
      dup.service.addMount('box-1', dup.org, { managed_volume: 'my-vol', target: '/mnt/data' }),
    ).rejects.toBeInstanceOf(ConflictException)
  })

  it('lists, gets (null when missing), and removes mounts', async () => {
    const box = makeBox({
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      volumes: [{ volumeId: 'vol-uuid-1', mountPath: '/mnt/data', readOnly: true }],
    })
    const { service, org, createdJobs } = createFixture(box)
    const expected = {
      source: '',
      managed_volume: 'vol-uuid-1',
      target: '/mnt/data',
      read_only: true,
      state: 'configured',
    }
    expect(await service.listMounts('box-1', 'org-1')).toEqual([expected])
    expect(await service.getMount('box-1', 'org-1', '/mnt/data')).toEqual(expected)
    expect(await service.getMount('box-1', 'org-1', '/missing')).toBeNull()

    await service.removeMount('box-1', org, '/mnt/data')
    expect(createdJobs).toEqual([
      { type: JobType.UNMOUNT_VOLUME, payload: { mountPath: '/mnt/data', volumeId: 'vol-uuid-1' } },
    ])
  })
})
