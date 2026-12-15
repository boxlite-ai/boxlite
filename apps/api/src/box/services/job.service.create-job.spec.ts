/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Logger } from '@nestjs/common'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { JobConflictError } from '../errors/job-conflict.error'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { JobService } from './job.service'

const snapshot = {
  id: 'box-1',
  state: BoxState.UNKNOWN,
  desiredState: BoxDesiredState.STARTED,
  pending: true,
  runnerId: 'runner-1',
  creationAdmission: BoxCreationAdmission.ADMITTED,
  updatedAt: new Date('2026-08-10T10:00:00.123Z'),
}

// The speculative first dispatch snapshots the Box while it is still pending;
// only this shape may accept the racing pending → admitted transition.
const pendingSnapshot = {
  ...snapshot,
  creationAdmission: BoxCreationAdmission.PENDING,
}

function makeService(query: jest.Mock) {
  const repository = { query, insert: jest.fn() }
  const redis = { lpush: jest.fn().mockResolvedValue(1) }
  const service = new JobService(repository as any, {} as any, redis as any, {} as any)
  return { service, repository, redis }
}

function create(service: JobService, direct: boolean) {
  return service.createJob(null, JobType.CREATE_BOX, 'runner-1', ResourceType.BOX, 'box-1', undefined, {
    direct,
    boxSnapshot: snapshot,
  })
}

function createAtSnapshot(service: JobService, fenceSnapshot: typeof snapshot, type: JobType = JobType.CREATE_BOX) {
  return service.createJob(null, type, 'runner-1', ResourceType.BOX, fenceSnapshot.id, undefined, {
    direct: true,
    boxSnapshot: fenceSnapshot,
  })
}

describe('JobService committed create snapshot fencing', () => {
  it.each([false, true])('inserts a direct=%s job only at the committed Box version', async (direct) => {
    const query = jest
      .fn()
      .mockImplementation(async (_sql, parameters) => [
        { id: parameters[0], status: parameters[3], createdAt: parameters[14], updatedAt: parameters[15] },
      ])
    const { service, redis } = makeService(query)

    const job = await create(service, direct)

    expect(job.status).toBe(direct ? JobStatus.IN_PROGRESS : JobStatus.PENDING)
    expect(query.mock.calls[0][0]).toContain('INSERT INTO job')
    expect(query.mock.calls[0][0]).toContain("interval '1 millisecond'")
    expect(query.mock.calls[0][0]).toContain('"creationAdmission" = $22')
    expect(query.mock.calls[0][1][22]).toEqual(snapshot.updatedAt)
    expect(redis.lpush).toHaveBeenCalledTimes(direct ? 0 : 1)
  })

  it('adds the admitted-admission branch only for a pending speculative create snapshot', () => {
    const query = jest.fn().mockResolvedValue([{ id: 'job-1' }])
    const { service } = makeService(query)

    createAtSnapshot(service, pendingSnapshot)

    const sql = query.mock.calls[0][0] as string
    expect(sql).toContain(`"creationAdmission" = 'admitted'`)
    expect(sql).toContain('"updatedAt" = "creationAdmissionUpdatedAt"')
    // The relaxed branch must still pin the lifecycle fields to the snapshot.
    expect(sql).toContain('AND state = $18')
  })

  it.each([
    ['an admitted snapshot', snapshot, JobType.CREATE_BOX],
    ['a destroy fence', pendingSnapshot, JobType.DESTROY_BOX],
  ])('keeps %s on the exact-version predicate', (_name, fenceSnapshot, type) => {
    const query = jest.fn().mockResolvedValue([{ id: 'job-1' }])
    const { service } = makeService(query)

    createAtSnapshot(service, fenceSnapshot, type)

    const sql = query.mock.calls[0][0] as string
    expect(sql).not.toContain(`"creationAdmission" = 'admitted'`)
    expect(sql).toContain('AND "creationAdmission" = $22')
  })

  it('turns a superseded snapshot into BoxConflictError without notifying a runner', async () => {
    const { service, redis } = makeService(jest.fn().mockResolvedValue([]))

    await expect(create(service, true)).rejects.toBeInstanceOf(BoxConflictError)
    expect(redis.lpush).not.toHaveBeenCalled()
  })

  it('turns a rejected admission into BoxConflictError for a pending speculative snapshot', async () => {
    const { service } = makeService(jest.fn().mockResolvedValue([]))

    await expect(createAtSnapshot(service, pendingSnapshot)).rejects.toBeInstanceOf(BoxConflictError)
  })

  it('preserves incomplete-job unique conflict mapping', async () => {
    const query = jest.fn().mockRejectedValue({ code: '23505', constraint: 'IDX_UNIQUE_INCOMPLETE_JOB' })
    const { service } = makeService(query)
    const log = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    try {
      await expect(create(service, false)).rejects.toBeInstanceOf(JobConflictError)
    } finally {
      log.mockRestore()
    }
  })
})
