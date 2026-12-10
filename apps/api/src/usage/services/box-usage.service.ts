/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, Injectable, Logger, NotFoundException, UnprocessableEntityException } from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { Repository } from 'typeorm'
import { USAGE_MAX_PERIODS } from '../../admin/utils/usage-query'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { isBoxId } from '../../box/utils/box-id.util'
import { BoxUsageDto, BoxUsagePeriodDto } from '../dto/box-usage.dto'
import {
  OrganizationBoxUsageDto,
  OrganizationUsageDto,
  OrganizationUsageQueryDto,
  OrganizationUsageSortBy,
  OrganizationUsageSortOrder,
} from '../dto/organization-usage.dto'
import { BoxUsagePeriodArchive } from '../entities/box-usage-period-archive.entity'
import { FinalizedUsagePeriod, InvalidUsagePeriodError, toUsageEventDto } from '../usage-event'

/** Exported so the integration suite EXPLAINs the query the read runs. */
export const ARCHIVED_PERIODS_SQL = `SELECT "organizationId", "boxId", region, "startAt", "endAt", cpu, gpu, mem, disk
  FROM box_usage_periods_archive
  WHERE "boxId" = $1 AND "organizationId" = $2 ORDER BY "startAt"`

const HOUR_MS = 60 * 60 * 1000
const DAY_MS = 24 * HOUR_MS
const DEFAULT_RANGE_MS = 30 * DAY_MS
const MAX_RANGE_MS = 92 * DAY_MS
const LONGEST_PERIOD_MS = 7 * DAY_MS
const DEFAULT_PAGE = 1
const DEFAULT_PAGE_SIZE = 20
const MAX_PAGE_SIZE = 100

const SORT_COLUMN: Record<OrganizationUsageSortBy, string> = {
  [OrganizationUsageSortBy.CPU_HOURS]: 'cpu_hours',
  [OrganizationUsageSortBy.MEMORY_GIB_HOURS]: 'mem_hours',
  [OrganizationUsageSortBy.DISK_GIB_HOURS]: 'disk_hours',
}

const SORT_DIRECTION: Record<OrganizationUsageSortOrder, 'ASC' | 'DESC'> = {
  [OrganizationUsageSortOrder.ASC]: 'ASC',
  [OrganizationUsageSortOrder.DESC]: 'DESC',
}

interface OrganizationUsageAggregateRow {
  periodCount: number | string
  boxCount: number | string
  cpuHours: number | string
  memoryGibHours: number | string
  diskGibHours: number | string
  items: OrganizationBoxUsageDto[]
}

/**
 * Builds the PostgreSQL aggregation query for organization per-Box usage.
 * Exported so the integration suite EXPLAINs the bounded index scan directly.
 * The upper bound on `endAt` keeps a historical range from scanning every later period:
 * periods roll over after 24 hours, and the week of slack covers a stalled rollover job.
 */
export function buildOrganizationBoxUsageSql(
  sortBy: OrganizationUsageSortBy = OrganizationUsageSortBy.CPU_HOURS,
  sortOrder: OrganizationUsageSortOrder = OrganizationUsageSortOrder.DESC,
  hasBoxIdFilter = false,
): string {
  const orderCol = SORT_COLUMN[sortBy]
  const orderDir = SORT_DIRECTION[sortOrder]
  const boxPredicate = hasBoxIdFilter ? ' AND "boxId" = $9' : ''
  return `
    WITH candidates AS MATERIALIZED (
      SELECT "boxId", region, "startAt", "endAt", cpu, gpu, mem, disk
      FROM box_usage_periods_archive
      WHERE "organizationId" = $1 AND "endAt" > $2 AND "endAt" < $3 AND "startAt" < $4${boxPredicate}
      LIMIT $5
    ),
    budget AS MATERIALIZED (
      SELECT count(*)::integer AS "periodCount" FROM candidates
    ),
    valid AS (
      SELECT
        "boxId",
        greatest("startAt", $2::timestamptz) AS clipped_start,
        least("endAt", $4::timestamptz) AS clipped_end,
        cpu::numeric AS cpu,
        round(mem::numeric, 6) AS mem,
        disk::numeric AS disk
      FROM candidates, budget
      WHERE budget."periodCount" <= $6
        AND "endAt" > "startAt"
        AND cpu::text NOT IN ('NaN', 'Infinity', '-Infinity') AND cpu >= 0 AND cpu <= 1e15
        AND gpu::text NOT IN ('NaN', 'Infinity', '-Infinity') AND gpu >= 0 AND gpu <= 1e15
        AND mem::text NOT IN ('NaN', 'Infinity', '-Infinity') AND mem >= 0 AND mem <= 1e15
        AND (mem = 0 OR round(mem::numeric, 6) > 0)
        AND disk::text NOT IN ('NaN', 'Infinity', '-Infinity') AND disk >= 0 AND disk <= 1e15
        AND btrim("boxId") <> '' AND char_length("boxId") <= 200
        AND btrim(region) <> '' AND char_length(region) <= 200
    ),
    per_box AS (
      SELECT
        "boxId",
        sum(cpu * extract(epoch FROM clipped_end - clipped_start) / 3600.0) AS cpu_hours,
        sum(mem * extract(epoch FROM clipped_end - clipped_start) / 3600.0) AS mem_hours,
        sum(disk * extract(epoch FROM clipped_end - clipped_start) / 3600.0) AS disk_hours
      FROM valid
      WHERE clipped_end > clipped_start
      GROUP BY "boxId"
    ),
    totals AS (
      SELECT
        count(*)::integer AS "boxCount",
        coalesce(round(sum(cpu_hours), 6), 0)::double precision AS "cpuHours",
        coalesce(round(sum(mem_hours), 6), 0)::double precision AS "memoryGibHours",
        coalesce(round(sum(disk_hours), 6), 0)::double precision AS "diskGibHours"
      FROM per_box
    ),
    paged AS (
      SELECT
        "boxId",
        round(cpu_hours, 6)::double precision AS "cpuHours",
        round(mem_hours, 6)::double precision AS "memoryGibHours",
        round(disk_hours, 6)::double precision AS "diskGibHours",
        row_number() OVER (ORDER BY ${orderCol} ${orderDir}, "boxId" ASC) AS rn
      FROM per_box
      ORDER BY ${orderCol} ${orderDir}, "boxId" ASC
      LIMIT $7 OFFSET $8
    )
    SELECT
      budget."periodCount",
      totals."boxCount",
      totals."cpuHours",
      totals."memoryGibHours",
      totals."diskGibHours",
      coalesce(
        (SELECT jsonb_agg(jsonb_build_object(
          'boxId', "boxId",
          'cpuHours', "cpuHours",
          'memoryGibHours', "memoryGibHours",
          'diskGibHours', "diskGibHours"
        ) ORDER BY rn) FROM paged),
        '[]'::jsonb
      ) AS items
    FROM budget, totals`
}

/** Lists archived usage periods per Box and aggregates archived usage across an organization. */
@Injectable()
export class BoxUsageService {
  private readonly logger = new Logger(BoxUsageService.name)

  constructor(
    @InjectRepository(BoxUsagePeriodArchive)
    private readonly archiveRepository: Repository<BoxUsagePeriodArchive>,
  ) {}

  async getUsage(boxId: string, organizationId: string): Promise<BoxUsageDto> {
    if (!isBoxId(boxId) || organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) throw this.notFound(boxId)

    const periods: FinalizedUsagePeriod[] = await this.archiveRepository.query(ARCHIVED_PERIODS_SQL, [
      boxId,
      organizationId,
    ])
    // Archived periods outlive the Box row, so the row is only asked when there are none.
    if (periods.length === 0 && !(await this.ownsBox(boxId, organizationId))) throw this.notFound(boxId)

    return { periods: periods.flatMap((period) => this.toDto(period)) }
  }

  /**
   * One organization's archived resource usage in [from, to), aggregated in PostgreSQL
   * with total resource-hours and a sorted, paginated per-Box breakdown.
   */
  async getOrganizationUsage(
    organizationId: string,
    query: OrganizationUsageQueryDto = {},
  ): Promise<OrganizationUsageDto> {
    const now = new Date()
    // A browser clock a little ahead of ours should not fail the request.
    const to = !query.to || query.to > now ? now : query.to
    const from = query.from ?? new Date(to.getTime() - DEFAULT_RANGE_MS)
    const rangeMs = to.getTime() - from.getTime()
    if (rangeMs <= 0) throw new BadRequestException('Usage `from` must be earlier than `to`')
    if (rangeMs > MAX_RANGE_MS) {
      throw new BadRequestException(`Usage range cannot exceed ${MAX_RANGE_MS / HOUR_MS} hours`)
    }

    const sortBy = query.sortBy ?? OrganizationUsageSortBy.CPU_HOURS
    const sortOrder = query.sortOrder ?? OrganizationUsageSortOrder.DESC
    const page = query.page ?? DEFAULT_PAGE
    const pageSize = query.pageSize ?? DEFAULT_PAGE_SIZE
    if (!Number.isInteger(page) || page < 1) throw new BadRequestException('Usage `page` must be at least 1')
    if (!Number.isInteger(pageSize) || pageSize < 1 || pageSize > MAX_PAGE_SIZE) {
      throw new BadRequestException(`Usage \`pageSize\` must be between 1 and ${MAX_PAGE_SIZE}`)
    }

    const boxIdFilter = query.boxId?.trim() || undefined
    const sql = buildOrganizationBoxUsageSql(sortBy, sortOrder, Boolean(boxIdFilter))
    const params: unknown[] = [
      organizationId,
      from,
      new Date(to.getTime() + LONGEST_PERIOD_MS),
      to,
      USAGE_MAX_PERIODS + 1,
      USAGE_MAX_PERIODS,
      pageSize,
      (page - 1) * pageSize,
    ]
    if (boxIdFilter) params.push(boxIdFilter)

    const [row]: OrganizationUsageAggregateRow[] = await this.archiveRepository.manager.transaction(async (manager) => {
      await manager.query(`SET LOCAL statement_timeout = '5s'`)
      return manager.query(sql, params)
    })

    if (!row || Number(row.periodCount) > USAGE_MAX_PERIODS) {
      throw new UnprocessableEntityException('Usage range has too many periods')
    }

    return {
      from,
      to,
      page,
      pageSize,
      total: {
        boxCount: Number(row.boxCount),
        cpuHours: Number(row.cpuHours),
        memoryGibHours: Number(row.memoryGibHours),
        diskGibHours: Number(row.diskGibHours),
      },
      items: Array.isArray(row.items)
        ? row.items.map((item) => ({
            boxId: item.boxId,
            cpuHours: Number(item.cpuHours),
            memoryGibHours: Number(item.memoryGibHours),
            diskGibHours: Number(item.diskGibHours),
          }))
        : [],
    }
  }

  /** The period as the usage export sends it to billing; none when it lasted no time or the export would refuse it. */
  private toDto(period: FinalizedUsagePeriod): BoxUsagePeriodDto[] {
    if (!(period.endAt.getTime() > period.startAt.getTime())) return []
    try {
      const event = toUsageEventDto(period)
      return [
        {
          start_at: event.startAt,
          end_at: event.endAt,
          cpu: Number(event.cpu),
          memory_gib: Number(event.mem),
          disk_gib: Number(event.disk),
        },
      ]
    } catch (error) {
      if (!(error instanceof InvalidUsagePeriodError)) throw error
      // The export blocks the same period, so it is never billed either.
      this.logger.warn(`Skipping an unexportable usage period of box ${period.boxId}: ${error.message}`)
      return []
    }
  }

  private async ownsBox(boxId: string, organizationId: string): Promise<boolean> {
    const rows: unknown[] = await this.archiveRepository.query(
      `SELECT 1 FROM box WHERE id = $1 AND "organizationId"::text = $2`,
      [boxId, organizationId],
    )
    return rows.length > 0
  }

  private notFound(boxId: string): NotFoundException {
    return new NotFoundException(`Box with ID ${boxId} not found`)
  }
}
