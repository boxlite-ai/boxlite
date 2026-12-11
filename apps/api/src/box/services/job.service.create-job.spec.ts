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

  it('turns a superseded snapshot into BoxConflictError without notifying a runner', async () => {
    const { service, redis } = makeService(jest.fn().mockResolvedValue([]))

    await expect(create(service, true)).rejects.toBeInstanceOf(BoxConflictError)
    expect(redis.lpush).not.toHaveBeenCalled()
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
