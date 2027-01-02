/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Controller,
  Get,
  Post,
  Body,
  Param,
  Query,
  UseGuards,
  Logger,
  Req,
  NotFoundException,
  Optional,
  Header,
} from '@nestjs/common'
import { Request } from 'express'
import { ApiOAuth2, ApiTags, ApiOperation, ApiBearerAuth, ApiResponse, ApiParam, ApiQuery } from '@nestjs/swagger'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import {
  JobDto,
  JobStatus,
  ListJobsQueryDto,
  PaginatedJobsDto,
  PollJobsResponseDto,
  UpdateJobStatusDto,
} from '../dto/job.dto'
import { ProxyWorkStore, Ticket } from '../outbound-proxy/proxy-work.store'
import { PROXY_CAPABILITY } from '../utils/proxy-runner'
import { JobService } from '../services/job.service'
import { JobAccessGuard } from '../guards/job-access.guard'
import { claimableOutbound, hasExtendedOutbound } from '../utils/extended-outbound'
import { canRunMigrationJob } from '../utils/runner-migration'

function declaredRunnerCapabilities(value: string): string[] {
  return value
    .split(',')
    .map((capability) => capability.trim())
    .filter(Boolean)
}

@ApiTags('jobs')
@Controller('jobs')
@UseGuards(RunnerAuthGuard)
@ApiOAuth2(['openid', 'profile', 'email'])
@ApiBearerAuth()
export class JobController {
  private readonly logger = new Logger(JobController.name)

  constructor(
    private readonly jobService: JobService,
    @Optional() private readonly proxyWork?: ProxyWorkStore,
  ) {}

  @Get()
  @ApiOperation({
    summary: 'List jobs for the runner',
    operationId: 'listJobs',
    description: 'Returns a paginated list of jobs for the runner, optionally filtered by status.',
  })
  @ApiQuery({
    name: 'capabilities',
    required: false,
    type: String,
    description: 'Comma-separated Runner capabilities for startup recovery.',
  })
  @ApiQuery({
    name: 'afterId',
    required: false,
    schema: { type: 'string', format: 'uuid' },
    description: 'List jobs in ascending ID order after this UUID. Start with the nil UUID.',
  })
  @ApiQuery({
    name: 'status',
    required: false,
    enum: JobStatus,
    enumName: 'JobStatus',
    example: JobStatus.PENDING,
    description: 'Filter jobs by status',
  })
  @ApiQuery({
    name: 'limit',
    required: false,
    type: Number,
    description: 'Maximum number of jobs to return (default: 100, max: 500)',
  })
  @ApiQuery({
    name: 'offset',
    required: false,
    type: Number,
    description: 'Number of jobs to skip for pagination (default: 0)',
  })
  @ApiResponse({
    status: 200,
    description: 'List of jobs for the runner',
    type: PaginatedJobsDto,
  })
  async listJobs(
    @RunnerContextDecorator() runnerContext: RunnerContext,
    @Query() query: ListJobsQueryDto,
  ): Promise<PaginatedJobsDto> {
    return await this.jobService.findJobsForRunner(
      runnerContext.runnerId,
      query.status,
      query.page,
      query.limit,
      query.afterId,
      query.capabilities === undefined ? undefined : declaredRunnerCapabilities(query.capabilities),
    )
  }

  @Get('poll')
  @Header('Cache-Control', 'no-store')
  @ApiOperation({
    summary: 'Long poll for jobs',
    operationId: 'pollJobs',
    description:
      'Long poll endpoint for runners to fetch pending jobs. Returns immediately if jobs are available, otherwise waits up to timeout seconds.',
  })
  @ApiQuery({
    name: 'timeout',
    required: false,
    type: Number,
    description: 'Timeout in seconds for long polling (default: 30, max: 60)',
  })
  @ApiQuery({
    name: 'limit',
    required: false,
    type: Number,
    description: 'Maximum number of jobs to return (default: 10, max: 100)',
  })
  @ApiQuery({
    name: 'capabilities',
    required: false,
    type: String,
    description:
      'Comma-separated capabilities the polling runner binary itself provides (e.g. filestore,volume-mount-options). Jobs that require a capability only return to a poll that declares it.',
  })
  @ApiResponse({
    status: 200,
    description:
      'Returned jobs have been claimed as IN_PROGRESS. A replacement runner can find them at startup with GET /jobs?status=IN_PROGRESS.',
    type: PollJobsResponseDto,
  })
  async pollJobs(
    @Req() req: Request,
    @RunnerContextDecorator() runnerContext: RunnerContext,
    @Query('timeout') timeout?: number,
    @Query('limit') limit?: number,
    @Query('capabilities') capabilities?: string,
  ): Promise<PollJobsResponseDto & { proxyTicket?: Ticket }> {
    this.logger.debug(`Runner ${runnerContext.runnerId} polling for jobs (timeout: ${timeout}s, limit: ${limit})`)

    const timeoutSeconds = timeout ? Math.min(Number(timeout), 60) : 30
    const limitNumber = limit ? Math.min(Number(limit), 100) : 10
    const declaredCapabilities = declaredRunnerCapabilities(capabilities ?? '')

    // Create AbortSignal from request's 'close' event
    const abortController = new AbortController()
    const onClose = () => {
      this.logger.debug(`Runner ${runnerContext.runnerId} disconnected during polling, aborting`)
      abortController.abort()
    }
    req.on('close', onClose)

    try {
      // Only the ticket travels with the ordinary batch. Authorization and
      // receipts still require the primary reference and the assigned Runner.
      const capable = this.proxyWork && declaredCapabilities.includes(PROXY_CAPABILITY)
      const token = capable && /^Bearer ([^\s]+)$/i.exec(req.headers?.authorization ?? '')?.[1]
      let proxyTicket: Ticket | undefined
      if (token && this.proxyWork) {
        try {
          proxyTicket = await this.proxyWork.poll(runnerContext.runnerId, token)
        } catch {
          // A stale health report or missing grant must not strand ordinary jobs.
          this.logger.debug('Proxy dispatch unavailable for this poll')
        }
      }
      // Bound recovery after a lost Redis wakeup below the operation deadline.
      const wait = proxyTicket ? 0 : token ? Math.min(timeoutSeconds, 5) : timeoutSeconds
      const jobs = await this.jobService.pollJobs(
        runnerContext.runnerId,
        limitNumber,
        wait,
        abortController.signal,
        declaredCapabilities,
      )
      this.logger.debug(`Returning ${jobs.length} jobs to runner ${runnerContext.runnerId}`)
      return proxyTicket ? { jobs, proxyTicket } : { jobs }
    } catch (error) {
      if (abortController.signal.aborted) {
        this.logger.debug(`Polling aborted for disconnected runner ${runnerContext.runnerId}`)
        return { jobs: [] } // Return empty array on disconnect
      }
      this.logger.error(`Error polling jobs for runner ${runnerContext.runnerId}: ${error.message}`, error.stack)
      throw error
    } finally {
      req.off('close', onClose)
    }
  }

  @Get(':jobId')
  @ApiQuery({
    name: 'capabilities',
    required: false,
    type: String,
    description: 'Comma-separated capabilities of the running worker',
  })
  @ApiOperation({
    summary: 'Get job details',
    operationId: 'getJob',
  })
  @ApiParam({
    name: 'jobId',
    description: 'ID of the job',
    type: 'string',
  })
  @ApiResponse({
    status: 200,
    description: 'Job details',
    type: JobDto,
  })
  @UseGuards(JobAccessGuard)
  async getJob(
    @RunnerContextDecorator() runnerContext: RunnerContext,
    @Param('jobId') jobId: string,
    @Query('capabilities') capabilities?: string,
  ): Promise<JobDto> {
    this.logger.log(`Runner ${runnerContext.runnerId} fetching job ${jobId}`)

    const job = await this.jobService.findOne(jobId)
    const declared = declaredRunnerCapabilities(capabilities ?? '')
    if (
      !job ||
      ((job.status === JobStatus.IN_PROGRESS || capabilities !== undefined) && !canRunMigrationJob(job, declared)) ||
      !claimableOutbound(job, declared) ||
      (hasExtendedOutbound(job) && !(await this.jobService.ownsStartup(job)))
    ) {
      throw new NotFoundException(`Job ${jobId} not found`)
    }

    const response = new JobDto(job)
    if (declared.includes('migration-start')) {
      const migrationKey = await this.jobService.supersededExport(job, runnerContext.runnerId)
      if (!migrationKey) throw new NotFoundException(`Job ${jobId} not found`)
      response.payload = JSON.stringify({ migrationKey })
    }
    return response
  }

  @Post(':jobId/status')
  @ApiOperation({
    summary: 'Update job status',
    operationId: 'updateJobStatus',
  })
  @ApiParam({
    name: 'jobId',
    description: 'ID of the job',
    type: 'string',
  })
  @ApiResponse({
    status: 200,
    description: 'Job status updated successfully',
    type: JobDto,
  })
  async updateJobStatus(
    @RunnerContextDecorator() runnerContext: RunnerContext,
    @Param('jobId') jobId: string,
    @Body() updateJobStatusDto: UpdateJobStatusDto,
  ): Promise<JobDto> {
    this.logger.debug(`Runner ${runnerContext.runnerId} updating job ${jobId} status to ${updateJobStatusDto.status}`)

    const reportedImageDigest =
      typeof updateJobStatusDto.reportedImage?.digest === 'string' ? updateJobStatusDto.reportedImage.digest : undefined

    // Keep the historical positional contract when the callback carries no
    // digest: only a reported image extends the call.
    const job = reportedImageDigest
      ? await this.jobService.updateRunnerJobStatus(
          jobId,
          runnerContext.runnerId,
          updateJobStatusDto.status,
          updateJobStatusDto.errorMessage,
          updateJobStatusDto.resultMetadata,
          reportedImageDigest,
        )
      : await this.jobService.updateRunnerJobStatus(
          jobId,
          runnerContext.runnerId,
          updateJobStatusDto.status,
          updateJobStatusDto.errorMessage,
          updateJobStatusDto.resultMetadata,
        )

    const response = new JobDto(job)
    if (hasExtendedOutbound(job)) delete response.payload
    return response
  }
}
