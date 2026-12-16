/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { GUARDS_METADATA } from '@nestjs/common/constants'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { JobDto, JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Job } from '../entities/job.entity'
import { JobAccessGuard } from '../guards/job-access.guard'
import { JobController } from './job.controller'

describe('JobController runner status updates', () => {
  it('authenticates the class through the runner-only guard path and keeps per-method access guards', () => {
    expect(Reflect.getMetadata(GUARDS_METADATA, JobController)).toEqual([RunnerAuthGuard])
    expect(Reflect.getMetadata(GUARDS_METADATA, JobController.prototype.getJob)).toContain(JobAccessGuard)
    expect(Reflect.getMetadata(GUARDS_METADATA, JobController.prototype.updateJobStatus) ?? []).not.toContain(
      JobAccessGuard,
    )
  })

  it('only supplies the extended startup payload to a capable worker with current ownership', async () => {
    const job = new Job({
      id: 'job-1',
      type: JobType.START_BOX,
      status: JobStatus.IN_PROGRESS,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })
    job.payload = JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } })
    const service = {
      findOne: jest.fn().mockResolvedValue(job),
      ownsStartup: jest.fn().mockResolvedValueOnce(false).mockResolvedValue(true),
      updateRunnerJobStatus: jest.fn().mockResolvedValue(job),
    }
    const controller = new JobController(service as any)
    const caller = { runnerId: 'runner-1' } as RunnerContext
    await expect(controller.getJob(caller, job.id)).rejects.toThrow('not found')
    await expect(controller.getJob(caller, job.id, 'extended-outbound')).rejects.toThrow('not found')
    await expect(controller.getJob(caller, job.id, 'filestore,extended-outbound')).resolves.toMatchObject({
      payload: job.payload,
    })
    for (let i = 0; i < 2; i++) {
      const response = await controller.updateJobStatus(caller, job.id, { status: JobStatus.IN_PROGRESS })
      expect(response.payload).toBeUndefined()
    }
    expect(job.payload).toContain('outbound')
  })

  it('passes the authenticated runner ID to the runner-facing service method', async () => {
    const job = new Job({
      id: 'job-1',
      type: JobType.START_BOX,
      status: JobStatus.COMPLETED,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })
    const jobService = {
      updateJobStatus: jest.fn().mockResolvedValue(job),
      updateRunnerJobStatus: jest.fn().mockResolvedValue(job),
    }
    const controller = new JobController(jobService as any)
    const runnerContext = { runnerId: 'runner-1' } as RunnerContext
    const update = {
      status: JobStatus.COMPLETED,
      errorMessage: 'runner error',
      resultMetadata: '{"exitCode":0}',
    }

    await expect(controller.updateJobStatus(runnerContext, job.id, update)).resolves.toEqual(new JobDto(job))
    expect(jobService.updateRunnerJobStatus).toHaveBeenCalledWith(
      job.id,
      runnerContext.runnerId,
      update.status,
      update.errorMessage,
      update.resultMetadata,
    )
    expect(jobService.updateJobStatus).not.toHaveBeenCalled()
  })
})
