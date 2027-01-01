/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  BadRequestException,
  ConflictException,
  GatewayTimeoutException,
  NotImplementedException,
} from '@nestjs/common'
import { Organization } from '../../organization/entities/organization.entity'
import { JobStatus, JobType } from '../dto/job.dto'
import { BoxState } from '../enums/box-state.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { BOX_RESIZE_CAPABILITY, RUNTIME_MOUNTS_CAPABILITY } from '../utils/runner-box-operations'
import { BoxRuntimeOperationsService } from './box-runtime-operations.service'

const org = { id: 'org-1' } as Organization
const id = 'box-1'
const target = '/mnt/data'
const volume = { volumeId: 'vol-1', mountPath: target, readOnly: true }
const mount = { source: '', managed_volume: volume.volumeId, target, read_only: true }

function fixture(state = BoxState.STARTED, capabilities = [BOX_RESIZE_CAPABILITY, RUNTIME_MOUNTS_CAPABILITY]) {
  const box = {
    id,
    organizationId: org.id,
    name: 'my-box',
    runnerId: 'runner-1',
    state,
    desiredState: state,
    cpu: 2,
    memoryMib: 2048,
    disk: 20,
    volumes: [] as (typeof volume)[],
  }
  const manager = {
    findOne: () => box,
    findOneBy: () => ({ id: box.runnerId, state: RunnerState.READY, capabilities }),
    exists: () => false,
    createQueryBuilder: () => ({
      update: jest.fn().mockReturnThis(),
      set: jest.fn().mockReturnThis(),
      where: jest.fn().mockReturnThis(),
      execute: jest.fn(),
    }),
  }
  const jobs: { type: JobType; payload: unknown }[] = []
  const result = { status: JobStatus.COMPLETED, getResultMetadata: jest.fn() }
  const events: string[] = []
  const invalidateAndWait = jest.fn(async () => {
    events.push('invalidate')
  })
  const waitJobCompletion = jest.fn(() => {
    events.push('terminal')
    return result
  })
  const service = new BoxRuntimeOperationsService(
    { transaction: (run: (m: typeof manager) => unknown) => run(manager) } as never,
    { findOneByIdOrName: () => box } as never,
    {
      createJob: jest.fn((_manager, type, _runner, _resource, _id, payload) => {
        jobs.push({ type, payload })
        return { id: 'job-1' }
      }),
      notifyRunner: jest.fn(),
      waitJobCompletion,
    } as never,
    { validateVolumes: () => new Map([['my-vol', { id: volume.volumeId }]]) } as never,
    {} as never,
    { assertOrganizationIsNotSuspended: jest.fn() } as never,
    { resolve: () => ({ maxCpuPerBox: 8, maxMemoryPerBox: 16, maxDiskPerBox: 100 }) } as never,
    { invalidateAndWait } as never,
  )
  return { box, jobs, result, events, invalidateAndWait, waitJobCompletion, service }
}

describe('BoxRuntimeOperationsService', () => {
  it.each([
    ['boxlite: stopped: handle is invalidated (code=11)', 409],
    ['boxlite: resource exhausted: no space left (code=20)', 429],
    ['boxlite: invalid state: exceeds online limit (code=4)', 409],
  ])('maps %s to HTTP %i', async (errorMessage, status) => {
    const { service, result } = fixture()
    Object.assign(result, { status: JobStatus.FAILED, errorMessage })
    await expect(service.resizeBox(id, org, { cpus: 3 })).rejects.toMatchObject({ status })
  })

  it('does not report requested resources when the runner omits the result', async () => {
    await expect(fixture().service.resizeBox(id, org, { cpus: 3 })).rejects.toMatchObject({ status: 500 })
  })

  it('allows reductions after downgrade and rejects further growth', async () => {
    const { service, box, jobs, result } = fixture()
    result.getResultMetadata.mockReturnValue({ cpus: 12, disk_size_gb: 110 })
    Object.assign(box, { cpu: 32, memoryMib: 32768, disk: 110 })
    await expect(service.resizeBox(id, org, { cpus: 12 })).resolves.toMatchObject({ cpus: 12 })
    await expect(service.resizeBox(id, org, { disk_size_gb: 111 })).rejects.toBeInstanceOf(BadRequestException)
    await expect(service.resizeBox(id, org, { cpus: 33 })).rejects.toBeInstanceOf(BadRequestException)
    await expect(service.resizeBox(id, org, { memory_mib: 32896 })).rejects.toBeInstanceOf(BadRequestException)
    expect(jobs).toEqual([{ type: JobType.RESIZE_BOX, payload: { cpus: 12 } }])
  })

  it('enqueues only valid changes and returns the actual allocation', async () => {
    const { service, result, jobs } = fixture()
    expect(await service.resizeBox(id, org, {})).toEqual({ disk_size_gb: 20, cpus: 2, memory_mib: 2048 })
    await expect(service.resizeBox(id, org, { disk_size_gb: 10 })).rejects.toBeInstanceOf(BadRequestException)
    const request = { cpus: 4, memory_mib: 4096, disk_size_gb: 30 }
    const actual = { ...request, disk_size_gb: 31 }
    result.getResultMetadata.mockReturnValue(actual)
    expect(await service.resizeBox(id, org, request)).toEqual(actual)
    expect(jobs).toEqual([{ type: JobType.RESIZE_BOX, payload: { cpus: 4, memoryMib: 4096, diskSizeGb: 30 } }])
    const old = fixture(BoxState.STARTED, [])
    await expect(old.service.resizeBox(id, org, request)).rejects.toBeInstanceOf(NotImplementedException)
  })

  it('rejects host and duplicate mounts and resolves a named volume', async () => {
    const { service, jobs, box, result } = fixture()
    await expect(service.addMount(id, org, { source: '/host', target })).rejects.toBeInstanceOf(BadRequestException)
    const input = { managed_volume: 'my-vol', target: `${target}/`, sub_path: 'team/app', read_only: true }
    result.getResultMetadata.mockReturnValue({ state: 'mounted' })
    expect(await service.addMount(id, org, input)).toEqual({ ...mount, sub_path: 'team/app', state: 'mounted' })
    box.volumes.push(volume)
    await expect(service.addMount(id, org, input)).rejects.toBeInstanceOf(ConflictException)
    expect(jobs).toEqual([{ type: JobType.MOUNT_VOLUME, payload: { ...volume, subpath: 'team/app' } }])
  })

  it('sweeps the stale lookup entry after the terminal poll, before the response', async () => {
    const identity = { id, organizationId: org.id, name: 'my-box' }
    const resize = fixture()
    resize.result.getResultMetadata.mockReturnValue({ cpus: 4, memory_mib: 2048, disk_size_gb: 20 })
    await resize.service.resizeBox(id, org, { cpus: 4 })
    expect(resize.events).toEqual(['terminal', 'invalidate'])
    expect(resize.invalidateAndWait).toHaveBeenCalledWith(identity)

    const add = fixture()
    await add.service.addMount(id, org, { ...mount, managed_volume: 'my-vol' })
    expect(add.invalidateAndWait).toHaveBeenCalledWith(identity)
    add.box.volumes.push(volume)
    await add.service.removeMount(id, org, target)
    expect(add.invalidateAndWait).toHaveBeenCalledTimes(2)
  })

  it('sweeps on a failed job too, without masking the mapped error or a failed sweep', async () => {
    const { service, result, invalidateAndWait, events } = fixture()
    Object.assign(result, { status: JobStatus.FAILED, errorMessage: 'boxlite: handle is invalidated (code=11)' })
    invalidateAndWait.mockImplementation(async () => {
      events.push('invalidate')
      throw new Error('redis down')
    })
    await expect(service.resizeBox(id, org, { cpus: 3 })).rejects.toMatchObject({ status: 409 })
    expect(events).toEqual(['terminal', 'invalidate'])
  })

  it('does not sweep before the job settles', async () => {
    const { service, invalidateAndWait, waitJobCompletion } = fixture()
    waitJobCompletion.mockImplementation(() => {
      throw new Error('timed out')
    })
    await expect(service.resizeBox(id, org, { cpus: 3 })).rejects.toBeInstanceOf(GatewayTimeoutException)
    expect(invalidateAndWait).not.toHaveBeenCalled()
  })

  it('lists, looks up and removes configured mounts', async () => {
    const { service, box, jobs } = fixture(BoxState.STOPPED)
    box.volumes.push(volume)
    const expected = { ...mount, state: 'configured' }
    expect(await service.listMounts(id, org.id)).toEqual([expected])
    expect(await service.getMount(id, org.id, target)).toEqual(expected)
    expect(await service.getMount(id, org.id, '/missing')).toBeNull()
    await service.removeMount(id, org, target)
    expect(jobs).toEqual([{ type: JobType.UNMOUNT_VOLUME, payload: { mountPath: target, volumeId: volume.volumeId } }])
  })
})
