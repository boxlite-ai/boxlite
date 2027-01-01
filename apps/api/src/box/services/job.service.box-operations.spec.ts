/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import type Redis from 'ioredis'
import { In, Repository } from 'typeorm'
import { BoxEvents } from '../constants/box-events.constants'
import { STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Box } from '../entities/box.entity'
import { Job } from '../entities/job.entity'
import { JobStateHandlerService } from './job-state-handler.service'
import { JobService } from './job.service'

const operations = [JobType.RESIZE_BOX, JobType.MOUNT_VOLUME, JobType.UNMOUNT_VOLUME]
const volume = { volumeId: 'vol-1', mountPath: '/data' }

function fixture(type: JobType, status = JobStatus.IN_PROGRESS) {
  const job = new Job({
    type,
    status,
    resourceType: ResourceType.BOX,
    resourceId: 'box-1',
    runnerId: 'runner-1',
    payload: JSON.stringify(type === JobType.RESIZE_BOX ? { cpus: 4, memoryMib: 4096, diskSizeGb: 30 } : volume),
  })
  job.updatedAt = new Date(0)
  const box = {
    id: job.resourceId,
    runnerId: job.runnerId,
    pending: true,
    cpu: 2,
    mem: 2,
    memoryMib: 2048,
    disk: 10,
    volumes: type === JobType.UNMOUNT_VOLUME ? [volume] : [],
  }
  const order: string[] = []
  let staged: Job
  const findOneBy = jest.fn().mockResolvedValue(job)
  const manager = {
    query: jest.fn(async (_sql: string, [input]: string[]) => {
      const [report]: Pick<Job, 'status' | 'resultMetadata'>[] = JSON.parse(input)
      order.push('job')
      staged = Object.assign(new Job(job), report)
      return [[{ ...staged, previousStatus: job.status }], 1]
    }),
    findOne: jest.fn(async (entity: typeof Job | typeof Box) => (entity === Job ? job : box)),
    save: jest.fn(async (_entity: typeof Job, saved: Job) => {
      order.push('job')
      staged = saved
      return saved
    }),
    update: jest.fn(async () => {
      order.push('box')
      return { affected: 1 }
    }),
  }
  const commit = jest.fn().mockResolvedValue(undefined)
  const transaction = jest.fn(async (run: (tx: typeof manager) => Promise<unknown>) => {
    const result = await run(manager)
    await commit()
    order.push('commit')
    findOneBy.mockResolvedValue(staged)
    return result
  })
  const find = jest.fn().mockResolvedValueOnce([]).mockResolvedValueOnce([job])
  // Only the transaction manager can write either entity in this fixture.
  const repository = { manager: { transaction }, find, findOneBy } as unknown as Repository<Job>
  const emit = jest.fn(() => order.push('event'))
  const handler = Object.create(JobStateHandlerService.prototype) as JobStateHandlerService
  Object.assign(handler, { eventEmitter: { emit } })
  const service = new JobService(repository, {} as Repository<Box>, {} as Redis, handler)
  return { service, job, manager, find, transaction, commit, emit, order }
}

describe('Box operation settlement', () => {
  it.each([JobStatus.COMPLETED, JobStatus.FAILED])(
    'commits the actual resize before acknowledging %s',
    async (status) => {
      const { service, job, manager, transaction, emit, order } = fixture(JobType.RESIZE_BOX)
      const disk = status === JobStatus.COMPLETED ? 30 : 10
      const effectiveAt = new Date('2026-12-15T01:02:03Z')
      const metadata = JSON.stringify({ cpus: 4, memory_mib: 4096, disk_size_gb: disk, effective_at: effectiveAt })

      const result = await service.updateRunnerJobStatus(job.id, job.runnerId, status, undefined, metadata)
      order.push('ack')

      expect(result.status).toBe(status)
      expect(transaction).toHaveBeenCalledTimes(1)
      expect(manager.update).toHaveBeenCalledWith(Box, job.resourceId, {
        cpu: 4,
        mem: 4,
        memoryMib: 4096,
        ...(status === JobStatus.COMPLETED && { disk }),
        pending: false,
      })
      expect(emit).toHaveBeenCalledWith(BoxEvents.RESOURCES_UPDATED, {
        box: expect.objectContaining({ cpu: 4, memoryMib: 4096, disk, pending: false }),
        effectiveAt,
      })
      expect(order).toEqual(['job', 'box', 'commit', 'event', 'ack'])
    },
  )

  it('keeps the runner and waitJobCompletion waiting while the resize commit is blocked', async () => {
    jest.useFakeTimers()
    try {
      const { service, job, commit, order } = fixture(JobType.RESIZE_BOX)
      const barrier = Promise.withResolvers<void>()
      commit.mockReturnValueOnce(barrier.promise)
      const poll = service.waitJobCompletion(job.id, 1000).then((result) => {
        order.push('poll')
        return result
      })
      const callback = service
        .updateRunnerJobStatus(job.id, job.runnerId, JobStatus.COMPLETED, undefined, '{"disk_size_gb":30}')
        .then(() => order.push('ack'))

      await jest.advanceTimersByTimeAsync(200)
      expect(order).toEqual(['job', 'box'])
      barrier.resolve()
      await callback
      await jest.advanceTimersByTimeAsync(100)
      await expect(poll).resolves.toMatchObject({ status: JobStatus.COMPLETED })
      expect(order).toEqual(['job', 'box', 'commit', 'event', 'ack', 'poll'])
    } finally {
      jest.useRealTimers()
    }
  })

  it('rejects the runner and publishes nothing if commit fails after both writes', async () => {
    const { service, job, commit, emit, order } = fixture(JobType.RESIZE_BOX)
    const failure = new Error('commit failed')
    commit.mockRejectedValueOnce(failure)
    await expect(
      service.updateRunnerJobStatus(job.id, job.runnerId, JobStatus.COMPLETED, undefined, '{"disk_size_gb":30}'),
    ).rejects.toBe(failure)
    expect(order).toEqual(['job', 'box'])
    expect(emit).not.toHaveBeenCalled()
  })

  it('also settles a partial resize in the direct status transaction', async () => {
    const { service, job, manager, order } = fixture(JobType.RESIZE_BOX)
    await service.updateJobStatus(job.id, JobStatus.FAILED, 'CPU failed', '{"memory_mib":4096,"disk_size_gb":10}')
    expect(manager.update).toHaveBeenCalledWith(Box, job.resourceId, { memoryMib: 4096, mem: 4, pending: false })
    expect(order).toEqual(['job', 'box', 'commit', 'event'])
  })

  it.each([JobType.MOUNT_VOLUME, JobType.UNMOUNT_VOLUME])('commits %s with the resulting mounts', async (type) => {
    const { service, job, manager, order } = fixture(type)
    await service.updateRunnerJobStatus(job.id, job.runnerId, JobStatus.COMPLETED)
    expect(manager.update).toHaveBeenCalledWith(Box, job.resourceId, {
      pending: false,
      volumes: type === JobType.MOUNT_VOLUME ? [volume] : [],
    })
    expect(order).toEqual(['job', 'box', 'commit'])
  })

  it.each(operations)('expires unclaimed %s and leaves a successor pending on late FAILED', async (type) => {
    const { service, job, manager, find, emit, order } = fixture(type, JobStatus.PENDING)
    await service.handleStaleJobs()

    expect(find.mock.calls[1][0].where).toContainEqual({
      status: JobStatus.PENDING,
      type: In(operations),
      updatedAt: expect.objectContaining({ type: 'lessThan', value: expect.any(Date) }),
    })
    expect(manager.save).toHaveBeenCalledWith(
      Job,
      expect.objectContaining({ status: JobStatus.FAILED, errorMessage: STALE_JOB_ERROR_REASON }),
    )
    expect(manager.update).toHaveBeenCalledWith(Box, job.resourceId, { pending: false })
    expect(order).toEqual(['job', 'box', 'commit'])

    // The pending Box now belongs to a successor on the same runner.
    manager.findOne.mockClear()
    manager.update.mockClear()
    await service.updateRunnerJobStatus(job.id, job.runnerId, JobStatus.FAILED, 'late', '{"disk_size_gb":30}')
    expect(manager.findOne).not.toHaveBeenCalled()
    await service.updateJobStatus(job.id, JobStatus.FAILED, 'late', '{"disk_size_gb":30}')
    expect(manager.update).not.toHaveBeenCalled()
    expect(emit).not.toHaveBeenCalled()
  })

  it('leaves an operation alone if the runner claimed it after the stale scan', async () => {
    const { service, job, manager } = fixture(JobType.RESIZE_BOX, JobStatus.PENDING)
    manager.findOne.mockResolvedValueOnce(Object.assign(new Job(job), { status: JobStatus.IN_PROGRESS }))
    await service.handleStaleJobs()
    expect(manager.save).not.toHaveBeenCalled()
    expect(manager.update).not.toHaveBeenCalled()
  })

  // Every replica's sweep lists the same stale rows and races to expire them
  // under the row lock. Only the write that moved the row warns, so one
  // timeout raises one alert however many replicas swept it.
  it.each([
    ['warns when its write expired the job', JobStatus.PENDING, true],
    ['stays silent when the job was renewed or settled first', JobStatus.IN_PROGRESS, false],
  ])('%s', async (_, lockedStatus, expired) => {
    const { service, job, manager } = fixture(JobType.RESIZE_BOX, JobStatus.PENDING)
    // A heartbeat, acknowledgement or another replica changed the row after
    // this replica's stale read.
    if (lockedStatus === JobStatus.IN_PROGRESS)
      manager.findOne.mockResolvedValueOnce(Object.assign(new Job(job), { status: lockedStatus }))
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    try {
      await service.handleStaleJobs()
      expect(warn.mock.calls.map(([message]) => String(message))).toEqual(
        expired ? [expect.stringContaining('failed due to timeout')] : [],
      )
      expect(manager.save).toHaveBeenCalledTimes(expired ? 1 : 0)
    } finally {
      warn.mockRestore()
    }
  })
})
