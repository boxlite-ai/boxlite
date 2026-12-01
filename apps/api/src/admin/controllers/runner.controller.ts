/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Body,
  BadRequestException,
  Controller,
  Delete,
  Get,
  Header,
  HttpCode,
  NotFoundException,
  Optional,
  Param,
  ParseUUIDPipe,
  Patch,
  Post,
  Query,
  UseGuards,
} from '@nestjs/common'
import {
  ApiBearerAuth,
  ApiExcludeEndpoint,
  ApiOAuth2,
  ApiOperation,
  ApiParam,
  ApiQuery,
  ApiResponse,
  ApiTags,
} from '@nestjs/swagger'
import { AdminCreateRunnerDto } from '../dto/create-runner.dto'
import { AdminRunnerDto } from '../dto/admin-runner.dto'
import { Audit, MASKED_AUDIT_VALUE, TypedRequest } from '../../audit/decorators/audit.decorator'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { RequiredApiRole } from '../../common/decorators/required-role.decorator'
import { RegionService } from '../../region/services/region.service'
import { CreateRunnerResponseDto } from '../../box/dto/create-runner-response.dto'
import { RunnerDto } from '../../box/dto/runner.dto'
import { RunnerService } from '../../box/services/runner.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { ProtectedJobQueue } from '../../box/services/protected-job-queue.service'

const schedulingRevision = (value: unknown) =>
  typeof value === 'string' && /^[0-9]{1,10}$/.test(value) ? value : undefined

@ApiTags('admin')
@Controller('admin/runners')
@UseGuards(CombinedAuthGuard, SystemActionGuard)
@RequiredApiRole([SystemRole.ADMIN])
@ApiOAuth2(['openid', 'profile', 'email'])
@ApiBearerAuth()
export class AdminRunnerController {
  constructor(
    private readonly runnerService: RunnerService,
    private readonly regionService: RegionService,
    @Optional() private readonly protectedJobs?: ProtectedJobQueue,
  ) {}

  @Post('proxy-rollout-readiness')
  @ApiExcludeEndpoint()
  @HttpCode(200)
  async proxyRolloutReadiness(@Body('runners') names: unknown, @Body('regionId') regionId?: unknown) {
    if (
      !Array.isArray(names) ||
      !names.length ||
      names.length > 100 ||
      new Set(names).size !== names.length ||
      names.some((name) => typeof name !== 'string' || !/^[A-Za-z0-9_.-]{2,255}$/.test(name))
    ) {
      throw new BadRequestException('Invalid expected V2 Runner names')
    }
    const region = typeof regionId === 'string' && /^[A-Za-z0-9_.-]{1,255}$/.test(regionId) ? regionId : undefined
    if (regionId !== undefined && region === undefined) {
      throw new BadRequestException('Invalid V2 Runner rollout region')
    }
    return { runners: await this.protectedJobs.probeFleet(names, region) }
  }

  @Get('proxy-downgrade-readiness')
  @ApiExcludeEndpoint()
  @Header('x-boxlite-proxy-downgrade-contract', 'v1')
  @HttpCode(204)
  async proxyDowngradeReadiness() {
    await this.protectedJobs.ensureDowngradeReady()
  }

  @Post()
  @HttpCode(201)
  @ApiOperation({
    summary: 'Create runner',
    operationId: 'adminCreateRunner',
  })
  @ApiResponse({
    status: 201,
    type: CreateRunnerResponseDto,
  })
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.RUNNER,
    targetIdFromResult: (result: RunnerDto) => result?.id,
    requestMetadata: {
      body: (req: TypedRequest<AdminCreateRunnerDto>) => ({
        domain: req.body?.domain,
        apiUrl: req.body?.apiUrl,
        proxyUrl: req.body?.proxyUrl,
        regionId: req.body?.regionId,
        name: req.body?.name,
        apiKey: MASKED_AUDIT_VALUE,
        apiVersion: req.body?.apiVersion,
      }),
    },
  })
  async create(@Body() createRunnerDto: AdminCreateRunnerDto): Promise<CreateRunnerResponseDto> {
    const region = await this.regionService.findOne(createRunnerDto.regionId)

    if (!region) {
      throw new NotFoundException('Region not found')
    }

    const { runner, apiKey } = await this.runnerService.create({
      domain: createRunnerDto.domain,
      apiUrl: createRunnerDto.apiUrl,
      proxyUrl: createRunnerDto.proxyUrl,
      regionId: createRunnerDto.regionId,
      name: createRunnerDto.name,
      apiKey: createRunnerDto.apiKey,
      apiVersion: createRunnerDto.apiVersion,
      cpu: createRunnerDto.cpu,
      memoryGiB: createRunnerDto.memoryGiB,
      diskGiB: createRunnerDto.diskGiB,
    })

    return CreateRunnerResponseDto.fromRunner(runner, apiKey)
  }

  @Get(':id')
  @HttpCode(200)
  @ApiOperation({
    summary: 'Get runner by ID',
    operationId: 'adminGetRunnerById',
  })
  @ApiResponse({
    status: 200,
    type: AdminRunnerDto,
  })
  @ApiParam({
    name: 'id',
    description: 'Runner ID',
    type: String,
  })
  async getRunnerById(@Param('id', ParseUUIDPipe) id: string): Promise<AdminRunnerDto> {
    return this.toAdminRunnerDto(await this.runnerService.findOneFullOrFail(id))
  }

  @Get()
  @HttpCode(200)
  @ApiOperation({
    summary: 'List all runners',
    operationId: 'adminListRunners',
  })
  @ApiResponse({
    status: 200,
    type: [AdminRunnerDto],
  })
  @ApiQuery({
    name: 'regionId',
    description: 'Filter runners by region ID',
    type: String,
    required: false,
  })
  async findAll(@Query('regionId') regionId?: string): Promise<AdminRunnerDto[]> {
    if (regionId) {
      return (await this.runnerService.findAllByRegionFull(regionId)).map((runner) => this.toAdminRunnerDto(runner))
    }
    return (await this.runnerService.findAllFull()).map((runner) => this.toAdminRunnerDto(runner))
  }

  @Patch(':id/scheduling')
  @HttpCode(200)
  @ApiOperation({
    summary: 'Update runner scheduling status',
    operationId: 'adminUpdateRunnerScheduling',
  })
  @ApiResponse({
    status: 204,
  })
  @Audit({
    action: AuditAction.UPDATE_SCHEDULING,
    targetType: AuditTarget.RUNNER,
    targetIdFromRequest: (req) => req.params.id,
    requestMetadata: {
      body: (req: TypedRequest<{ unschedulable: boolean }>) => ({
        unschedulable: req.body?.unschedulable,
      }),
    },
  })
  async updateSchedulingStatus(
    @Param('id', ParseUUIDPipe) id: string,
    @Body('unschedulable') unschedulable: boolean,
  ): Promise<void> {
    await this.runnerService.updateSchedulingStatus(id, unschedulable)
  }

  @Get(':id/proxy-rollout-hold')
  @ApiExcludeEndpoint()
  async proxyRolloutHold(@Param('id', ParseUUIDPipe) id: string) {
    return this.runnerService.getProxyRolloutHold(id)
  }

  @Patch(':id/proxy-rollout-hold')
  @ApiExcludeEndpoint()
  @HttpCode(200)
  @Audit({
    action: AuditAction.UPDATE_SCHEDULING,
    targetType: AuditTarget.RUNNER,
    targetIdFromRequest: (req) => req.params.id,
    requestMetadata: {
      body: (req: TypedRequest<{ held?: unknown; legacy?: unknown; revision?: unknown }>) => ({
        proxyRolloutHold: true,
        held: typeof req.body?.held === 'boolean' ? req.body.held : undefined,
        legacy: req.body?.legacy === true,
        revision: schedulingRevision(req.body?.revision),
      }),
    },
  })
  async updateProxyRolloutHold(
    @Param('id', ParseUUIDPipe) id: string,
    @Body('held') held: unknown,
    @Body('revision') revision: unknown,
    @Body('legacy') legacy?: unknown,
  ) {
    if (typeof held !== 'boolean' || (legacy !== undefined && (legacy !== true || !held))) {
      throw new BadRequestException('Invalid Runner rollout hold')
    }
    const expectedRevision = schedulingRevision(revision)
    if (!held && !expectedRevision) throw new BadRequestException('A reviewed Runner scheduling revision is required')
    if (legacy) await this.protectedJobs.ensureDowngradeReady()
    return { changed: await this.runnerService.updateProxyRolloutHold(id, held, expectedRevision, legacy === true) }
  }

  @Delete(':id')
  @HttpCode(204)
  @ApiOperation({
    summary: 'Delete runner',
    operationId: 'adminDeleteRunner',
  })
  @ApiResponse({
    status: 204,
  })
  @ApiParam({
    name: 'id',
    description: 'Runner ID',
    type: String,
  })
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.RUNNER,
    targetIdFromRequest: (req) => req.params.id,
  })
  async delete(@Param('id', ParseUUIDPipe) id: string): Promise<void> {
    return this.runnerService.remove(id)
  }

  private toAdminRunnerDto(runner: AdminRunnerDto & { apiKey?: string }): AdminRunnerDto {
    const { apiKey: _apiKey, ...safeRunner } = runner
    return safeRunner
  }
}
