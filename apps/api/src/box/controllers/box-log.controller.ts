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
import { OrganizationService } from '../../organization/services/organization.service'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { BoxRepository } from '../repositories/box.repository'
import { BoxService } from '../services/box.service'
import { isBoxId } from '../utils/box-id.util'

const DAY_MS = 86_400_000
const MAX_RANGE_MS = 3 * DAY_MS
const MAX_LIMIT = 500
const VALID_SOURCES = new Set(['main', 'exec'])
const VALID_STREAMS = new Set(['stdout', 'stderr'])

interface BoxLogRow {
  timestamp_ms: number | string
  source: 'main' | 'exec'
  stream: 'stdout' | 'stderr'
  execution_id: string
  body: string
}

// Webpack copies src/assets alongside main.js. Jest runs the source directly.
const runtimeLogsSql = readFileSync(
  join(
    __dirname,
    existsSync(join(__dirname, 'assets', 'box-runtime-logs.sql')) ? 'assets' : '../../assets',
    'box-runtime-logs.sql',
  ),
  'utf8',
)

function parseOptionalString(raw: unknown, label: string): string | undefined {
  if (raw === undefined) return undefined
  if (typeof raw !== 'string') {
    throw new BadRequestException(`Expected ${label} to be a single string`)
  }
  return raw
}

function parseOptionalEpochMs(raw: unknown, fallback: number): number {
  if (raw === undefined) return fallback
  if (typeof raw !== 'string' || raw.trim() === '') {
    throw new BadRequestException('Expected a range up to three days in epoch milliseconds')
  }
  return Number(raw)
}

function parseOptionalLimit(raw: unknown): number {
  if (raw === undefined) return MAX_LIMIT
  if (typeof raw !== 'string' || raw.trim() === '') {
    throw new BadRequestException(`Expected limit between 1 and ${MAX_LIMIT}`)
  }
  return Number(raw)
}

@ApiExcludeController()
@Controller()
export class BoxLogController {
  constructor(
    private readonly boxes: BoxRepository,
    private readonly service: BoxService,
    private readonly organizations: OrganizationService,
    private readonly clickhouse: ClickHouseService,
  ) {}

  @Post('runners/me/box-log-owners')
  @HttpCode(200)
  @UseGuards(CombinedAuthGuard, RunnerAuthGuard)
  async owners(@RunnerContextDecorator() runner: RunnerContext, @Body() ids: unknown) {
    if (
      !runner.runnerId ||
      !Array.isArray(ids) ||
      ids.length < 1 ||
      ids.length > 128 ||
      !ids.every((id) => typeof id === 'string' && id.length <= 128)
    ) {
      throw new BadRequestException('Expected up to 128 Box IDs')
    }
    const publicIds = ids.filter(isBoxId)
    if (!publicIds.length) return {}

    const assigned = await this.boxes.find({
      select: { id: true, organizationId: true },
      where: {
        runnerId: runner.runnerId,
        id: In(publicIds),
        organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION),
      },
    })
    if (!assigned.length) return {}

    const orgIds = [...new Set(assigned.map((box) => box.organizationId))]
    const enabledOrgs = await this.organizations.findRuntimeLogsEnabledIds(orgIds)
    return Object.fromEntries(
      assigned
        .filter((box) => enabledOrgs.has(box.organizationId))
        .map((box) => [box.id, { organizationId: box.organizationId }]),
    )
  }

  @Get('box/:boxIdOrName/logs')
  @Header('Cache-Control', 'private, no-store')
  @UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard, AuthenticatedRateLimitGuard)
  async logs(
    @AuthContext() caller: OrganizationAuthContext,
    @Param('boxIdOrName') name: string,
    @Query('from') rawFrom?: unknown,
    @Query('to') rawTo?: unknown,
    @Query('source') rawSource?: unknown,
    @Query('stream') rawStream?: unknown,
    @Query('executionId') rawExecutionId?: unknown,
    @Query('limit') rawLimit?: unknown,
  ) {
    const now = Date.now()
    const end = parseOptionalEpochMs(rawTo, now)
    const start = parseOptionalEpochMs(rawFrom, end - 3_600_000)
    if (
      !Number.isSafeInteger(start) ||
      !Number.isSafeInteger(end) ||
      start < 0 ||
      start >= end ||
      end - start > MAX_RANGE_MS ||
      end > now + 60_000
    ) {
      throw new BadRequestException('Expected a range up to three days in epoch milliseconds')
    }
    const source = parseOptionalString(rawSource, 'source')
    if (source !== undefined && !VALID_SOURCES.has(source)) {
      throw new BadRequestException('Expected source to be main or exec')
    }
    const stream = parseOptionalString(rawStream, 'stream')
    if (stream !== undefined && !VALID_STREAMS.has(stream)) {
      throw new BadRequestException('Expected stream to be stdout or stderr')
    }
    const executionId = parseOptionalString(rawExecutionId, 'executionId')
    if (executionId !== undefined && executionId.length > 128) {
      throw new BadRequestException('Expected executionId up to 128 characters')
    }
    const parsedLimit = parseOptionalLimit(rawLimit)
    if (!Number.isInteger(parsedLimit) || parsedLimit < 1 || parsedLimit > MAX_LIMIT) {
      throw new BadRequestException(`Expected limit between 1 and ${MAX_LIMIT}`)
    }

    if (!caller?.organizationId) throw new ForbiddenException()
    if (!this.clickhouse.isConfigured()) throw new ServiceUnavailableException('Box runtime logs are disabled')

    const enabledOrgs = await this.organizations.findRuntimeLogsEnabledIds([caller.organizationId])
    if (!enabledOrgs.has(caller.organizationId)) {
      throw new ForbiddenException('Runtime logs are not enabled for this organization')
    }

    const box = await this.service.findOneByIdOrName(name, caller.organizationId)
    if (box.organizationId !== caller.organizationId) throw new ForbiddenException()

    const rows = await this.clickhouse.query<BoxLogRow>(runtimeLogsSql, {
      org: caller.organizationId,
      box: box.id,
      from_ms: start,
      to_ms: end,
      source: source ?? '',
      stream: stream ?? '',
      execution_id: executionId ?? '',
      fetch_limit: parsedLimit + 1,
    })

    const hasMore = rows.length > parsedLimit
    const items = (hasMore ? rows.slice(0, parsedLimit) : rows).reverse().map((row) => ({
      timestamp: new Date(Number(row.timestamp_ms)).toISOString(),
      source: row.source,
      stream: row.stream,
      executionId: row.execution_id,
      body: row.body,
    }))

    return { items, hasMore }
  }
}
