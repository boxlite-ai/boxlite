import {
  BadRequestException,
  Body,
  Controller,
  Get,
  ForbiddenException,
  Headers,
  HttpCode,
  Param,
  ParseUUIDPipe,
  Post,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { ProtectedBootstrapService } from '../services/protected-bootstrap.service'
import { ProtectedJobQueue } from '../services/protected-job-queue.service'
import { isBoxId } from '../utils/box-id.util'
import { validate as isUuid } from 'uuid'

@ApiExcludeController()
@Controller('runners/protected-bootstrap')
@UseGuards(CombinedAuthGuard, RunnerAuthGuard)
export class ProtectedBootstrapController {
  constructor(
    private readonly bootstrap: ProtectedBootstrapService,
    private readonly jobs: ProtectedJobQueue,
  ) {}

  @Get('jobs/v1/poll')
  async pollJobs(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization?: string,
    @Headers('x-boxlite-protected-ready') ready?: string,
    @Headers('x-boxlite-protected-udp') udp?: string,
  ) {
    return { jobs: await this.jobs.poll(context.runnerId, authorization, ready === 'true', true, udp === 'true') }
  }

  @Get('jobs/v1/recover')
  async recoverJobs(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization?: string,
    @Headers('x-boxlite-protected-ready') ready?: string,
    @Headers('x-boxlite-protected-udp') udp?: string,
  ) {
    return { jobs: await this.jobs.poll(context.runnerId, authorization, ready === 'true', false, udp === 'true') }
  }

  @Post('jobs/v1/:jobId/authorize')
  @HttpCode(200)
  async authorizeJob(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Param('jobId', new ParseUUIDPipe()) jobId: string,
    @Body() request: { box_id: unknown; fingerprint?: string; native_id?: string; replay?: boolean },
  ) {
    const boxId = request?.box_id
    if (typeof boxId !== 'string' || !(isBoxId(boxId) || isUuid(boxId))) {
      throw new BadRequestException('Invalid protected job Box')
    }
    if (
      (request.fingerprint !== undefined && typeof request.fingerprint !== 'string') ||
      (request.native_id !== undefined && typeof request.native_id !== 'string') ||
      (request.replay !== undefined && typeof request.replay !== 'boolean')
    ) {
      throw new BadRequestException('Invalid protected job authorization data')
    }
    return this.bootstrap.authorizeQueued(
      context.runnerId,
      authorization,
      jobId,
      boxId,
      request.fingerprint,
      request.native_id,
      request.replay === true,
    )
  }

  @Post('jobs/v1/:jobId/result')
  @HttpCode(204)
  async finishJob(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Param('jobId', new ParseUUIDPipe()) jobId: string,
    @Body() evidence: unknown,
  ) {
    const boxId = (evidence as { box_id?: unknown } | null)?.box_id
    if (typeof boxId !== 'string' || !(isBoxId(boxId) || isUuid(boxId))) {
      throw new BadRequestException('Invalid protected job Box')
    }
    await this.jobs.finish(context.runnerId, authorization, boxId, jobId, evidence)
  }

  @Post('jobs/v1/:jobId/ordinary-create')
  @HttpCode(204)
  async authorizeOrdinaryCreateJob(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Param('jobId', new ParseUUIDPipe()) jobId: string,
    @Body('box_id') boxId: unknown,
  ) {
    if (typeof boxId !== 'string' || !(isBoxId(boxId) || isUuid(boxId))) {
      throw new BadRequestException('Invalid ordinary create Box')
    }
    try {
      await this.bootstrap.authorizeOrdinaryCreate(context.runnerId, authorization, boxId, jobId)
    } catch {
      throw new ForbiddenException('Ordinary create assignment is unconfirmed')
    }
  }

  @Get('identity')
  async identity(@RunnerContextDecorator() context: RunnerContext, @Headers('authorization') authorization?: string) {
    return this.bootstrap.identity(context.runnerId, authorization)
  }

  @Post('ordinary-create')
  @HttpCode(200)
  async ordinaryCreate(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Body('box_id') boxId: unknown,
  ) {
    if (typeof boxId !== 'string' || !(isBoxId(boxId) || isUuid(boxId))) {
      throw new BadRequestException('Invalid ordinary create Box')
    }
    return this.bootstrap.authorizeOrdinaryCreate(context.runnerId, authorization, boxId)
  }

  @Post('authorize')
  @HttpCode(200)
  async authorize(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Body() request: Parameters<ProtectedBootstrapService['authorize']>[2],
  ) {
    if (!request || typeof request.box_id !== 'string' || !(isBoxId(request.box_id) || isUuid(request.box_id))) {
      throw new BadRequestException('Invalid protected bootstrap Box')
    }
    return this.bootstrap.authorize(context.runnerId, authorization, request)
  }
}
