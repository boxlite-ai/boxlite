// SPDX-License-Identifier: AGPL-3.0-only
import {
  BadRequestException,
  Body,
  Controller,
  ForbiddenException,
  Get,
  Header,
  HttpCode,
  Param,
  Post,
  Query,
  ServiceUnavailableException,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { existsSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { In, Not } from 'typeorm'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { ClickHouseService } from '../../clickhouse/clickhouse.service'
import { AuthContext } from '../../common/decorators/auth-context.decorator'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { BoxRepository } from '../repositories/box.repository'
import { BoxService } from '../services/box.service'
import { isBoxId } from '../utils/box-id.util'

const day = 86400000
// Webpack copies src/assets alongside main.js. Jest runs the source directly.
const historySql = readFileSync(
  join(
    __dirname,
    existsSync(join(__dirname, 'assets', 'box-metric-history.sql')) ? 'assets' : '../../assets',
    'box-metric-history.sql',
  ),
  'utf8',
)

@ApiExcludeController()
@Controller()
export class BoxMetricController {
  constructor(
    private readonly boxes: BoxRepository,
    private readonly service: BoxService,
    private readonly clickhouse: ClickHouseService,
  ) {}

  @Post('runners/me/box-metric-owners')
  @HttpCode(200)
  @UseGuards(CombinedAuthGuard, RunnerAuthGuard)
  async owners(@RunnerContextDecorator() runner: RunnerContext, @Body() ids: unknown) {
    if (
      !runner.runnerId ||
      !Array.isArray(ids) ||
      ids.length < 1 ||
      ids.length > 128 ||
      !ids.every((id) => typeof id === 'string' && id.length <= 128)
    )
      throw new BadRequestException('Expected up to 128 Box IDs')
    const publicIds = ids.filter(isBoxId)
    if (!publicIds.length) return {}
    const assigned = await this.boxes.find({
      select: { id: true, organizationId: true, createdAt: true },
      where: {
        runnerId: runner.runnerId,
        id: In(publicIds),
        organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION),
      },
    })
    return Object.fromEntries(
      assigned.map((box) => [box.id, { organizationId: box.organizationId, assignedAtMs: box.createdAt.getTime() }]),
    )
  }

  @Get('box/:boxIdOrName/metrics/history')
  @Header('Cache-Control', 'private, no-store')
  @UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard, AuthenticatedRateLimitGuard)
  async history(
    @AuthContext() caller: OrganizationAuthContext,
    @Param('boxIdOrName') name: string,
    @Query('from') from?: string,
    @Query('to') to?: string,
  ) {
    const now = Date.now()
    const end = to === undefined ? now : Number(to)
    const start = from === undefined ? end - 3600000 : Number(from)
    if (
      !Number.isSafeInteger(start) ||
      !Number.isSafeInteger(end) ||
      start < 0 ||
      start >= end ||
      end - start > 7 * day ||
      end > now + 60000
    )
      throw new BadRequestException('Expected a range up to seven days in epoch milliseconds')
    if (!caller.organizationId) throw new ForbiddenException()
    if (!this.clickhouse.isConfigured()) throw new ServiceUnavailableException('Box history is disabled')
    const box = await this.service.findOneByIdOrName(name, caller.organizationId)
    if (box.organizationId !== caller.organizationId) throw new ForbiddenException()
    return this.clickhouse.query(historySql, { org: caller.organizationId, box: box.id, from_ms: start, to_ms: end })
  }
}
