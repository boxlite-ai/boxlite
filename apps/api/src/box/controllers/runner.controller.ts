/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Body,
  Controller,
  Get,
  Logger,
  Post,
  Param,
  UseGuards,
  HttpCode,
  NotFoundException,
  ParseUUIDPipe,
  UnauthorizedException,
} from '@nestjs/common'
import { RunnerService } from '../services/runner.service'
import { ApiOAuth2, ApiTags, ApiOperation, ApiBearerAuth, ApiResponse, ApiParam } from '@nestjs/swagger'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { RequiredApiRole } from '../../common/decorators/required-role.decorator'
import { SystemRole } from '../../user/enums/system-role.enum'
import { ProxyGuard } from '../guards/proxy.guard'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { OrGuard } from '../../auth/or.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { RegionRunnerAccessGuard } from '../guards/region-runner-access.guard'
import { RegionBoxAccessGuard } from '../guards/region-box-access.guard'
import { RunnerFullDto } from '../dto/runner-full.dto'
import { RunnerHealthcheckDto, RunnerHealthcheckResponseDto } from '../dto/runner-health.dto'
import { supportedImages } from '../constants/curated-images.constant'

@ApiTags('runners')
@Controller('runners')
@UseGuards(CombinedAuthGuard, AuthenticatedRateLimitGuard)
@ApiOAuth2(['openid', 'profile', 'email'])
@ApiBearerAuth()
export class RunnerController {
  private readonly logger = new Logger(RunnerController.name)

  constructor(private readonly runnerService: RunnerService) {}

  @Get('/me')
  @UseGuards(RunnerAuthGuard)
  @ApiOperation({
    summary: 'Get info for authenticated runner',
    operationId: 'getInfoForAuthenticatedRunner',
  })
  @ApiResponse({
    status: 200,
    description: 'Runner info',
    type: RunnerFullDto,
  })
  async getInfoForAuthenticatedRunner(@RunnerContextDecorator() runnerContext: RunnerContext): Promise<RunnerFullDto> {
    // The auth context may be up to 60 seconds old: a key rotated in place must not
    // reach the previous key's holder, so the row is read uncached and must still
    // carry the credential that authenticated.
    const runner = await this.runnerService.findOneFullUncachedOrFail(runnerContext.runnerId)
    if (runner.apiKey !== runnerContext.runner.apiKey) {
      throw new UnauthorizedException('Runner API key is no longer valid')
    }
    return runner
  }

  @Get('/by-box/:boxId')
  @HttpCode(200)
  @ApiOperation({
    summary: 'Get runner by box ID',
    operationId: 'getRunnerByBoxId',
  })
  @ApiResponse({
    status: 200,
    type: RunnerFullDto,
  })
  @UseGuards(OrGuard([SystemActionGuard, ProxyGuard, RegionBoxAccessGuard]))
  @RequiredApiRole([SystemRole.ADMIN])
  async getRunnerByBoxId(@Param('boxId') boxId: string): Promise<RunnerFullDto> {
    const runner = await this.runnerService.findByBoxId(boxId)

    if (!runner) {
      throw new NotFoundException('Runner not found')
    }

    return RunnerFullDto.fromRunner(runner)
  }

  @Get(':id/full')
  @HttpCode(200)
  @ApiOperation({
    summary: 'Get runner by ID',
    operationId: 'getRunnerFullById',
  })
  @ApiResponse({
    status: 200,
    type: RunnerFullDto,
  })
  @ApiParam({
    name: 'id',
    description: 'Runner ID',
    type: String,
  })
  @UseGuards(OrGuard([SystemActionGuard, ProxyGuard, RegionRunnerAccessGuard]))
  @RequiredApiRole([SystemRole.ADMIN])
  async getRunnerByIdFull(@Param('id', ParseUUIDPipe) id: string): Promise<RunnerFullDto> {
    // The full read must see this instant's row: a delete on another instance
    // within the lookup cache's window would otherwise still answer 200 from
    // the snapshot. The /me route reads uncached for the same reason.
    const runner = await this.runnerService.findOneUncachedOrFail(id)
    return RunnerFullDto.fromRunner(runner)
  }

  @Post('healthcheck')
  @HttpCode(200)
  @ApiOperation({
    summary: 'Runner healthcheck',
    operationId: 'runnerHealthcheck',
    description:
      'Endpoint for version 2 runners to send healthcheck and metrics. Updates lastChecked timestamp and runner metrics.',
  })
  @ApiResponse({
    status: 200,
    description: 'Healthcheck received, with the deployment context a startup may consume',
    type: RunnerHealthcheckResponseDto,
  })
  async runnerHealthcheck(
    @RunnerContextDecorator() runnerContext: RunnerContext,
    @Body() healthcheck: RunnerHealthcheckDto,
  ): Promise<RunnerHealthcheckResponseDto> {
    await this.runnerService.updateRunnerHealth(
      runnerContext.runnerId,
      healthcheck.domain,
      healthcheck.apiUrl,
      healthcheck.proxyUrl,
      healthcheck.serviceHealth,
      healthcheck.metrics,
      healthcheck.appVersion,
      healthcheck.supportsPrivileged,
      {
        nestedVirtualizationEnabled: healthcheck.nestedVirtualizationEnabled,
        capabilities: healthcheck.capabilities,
        cpuModel: healthcheck.cpuModel,
        cpuFingerprint: healthcheck.cpuFingerprint,
      },
      // Field absent = the runner verified it has no disk to advertise; a
      // null clears the stored identity (the poller caller passes undefined
      // and keeps whatever is stored).
      healthcheck.dataDiskRef ?? null,
    )

    // The effective curated set rides every answer, so a runner starting up
    // learns it on its first healthcheck. A runner consumes the list once for
    // its startup image prewarm; a curated rotation reaches the runner's
    // healthcheck cache on the next tick but pulls happen at its next restart.
    // An operator env that cannot be parsed must not fail this endpoint: the
    // health is already recorded, and the box-create boundary surfaces the
    // misconfiguration loudly where it matters.
    let curatedImageRefs: string[] = []
    try {
      curatedImageRefs = supportedImages().map(({ ref }) => ref)
    } catch (error) {
      this.logger.warn(
        `Runner ${runnerContext.runnerId} healthcheck: skipping curated image handback, operator image config is invalid: ${error instanceof Error ? error.message : String(error)}`,
      )
    }
    return { curatedImageRefs }
  }
}
