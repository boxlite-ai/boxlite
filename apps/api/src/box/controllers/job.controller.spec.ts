/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { GUARDS_METADATA } from '@nestjs/common/constants'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { JobDto, JobStatus, JobType, ResourceType, UpdateJobStatusDto } from '../dto/job.dto'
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

  // The reported digest extends the historical call by exactly one positional
  // argument and nothing else: an older runner whose callback omits
  // reportedImage keeps the five-argument shape above.
  it('forwards a reported image digest as the sixth argument', async () => {
    const job = new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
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
    const digest = 'sha256:' + 'a'.repeat(64)
    const update = {
      status: JobStatus.COMPLETED,
      reportedImage: { digest },
    }

    await expect(controller.updateJobStatus(runnerContext, job.id, update)).resolves.toBeInstanceOf(JobDto)
    expect(jobService.updateRunnerJobStatus).toHaveBeenCalledWith(
      job.id,
      runnerContext.runnerId,
      update.status,
      undefined,
      undefined,
      digest,
    )
    expect(jobService.updateJobStatus).not.toHaveBeenCalled()
  })

  // A digest that survives @IsObject but is not a string falls back to the
  // historical five-argument call rather than forwarding a value the pin
  // writer would refuse anyway.
  it('falls back to the five-argument call when the digest is not a string', async () => {
    const job = new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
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
    // The runtime guard is what rejects non-string digests (validation only
    // checks the object shape), so the type lie is the point of the test.
    const update = {
      status: JobStatus.COMPLETED,
      reportedImage: { digest: 123 },
    } as unknown as UpdateJobStatusDto

    await expect(controller.updateJobStatus(runnerContext, job.id, update)).resolves.toBeInstanceOf(JobDto)
    expect(jobService.updateRunnerJobStatus).toHaveBeenCalledWith(
      job.id,
      runnerContext.runnerId,
      update.status,
      undefined,
      undefined,
    )
  })
})
