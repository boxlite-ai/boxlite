/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  BadRequestException,
  Injectable,
  Logger,
  NotFoundException,
  ServiceUnavailableException,
  UnprocessableEntityException,
} from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import axios from 'axios'
import { Repository } from 'typeorm'
import { USAGE_MAX_ITEMS, USAGE_MAX_PERIODS } from '../../admin/utils/usage-query'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { isBoxId } from '../../box/utils/box-id.util'
import { BoxUsageDto, BoxUsagePeriodDto } from '../dto/box-usage.dto'
import { OrganizationUsageDto, OrganizationUsageQueryDto, UsageAmountDto } from '../dto/organization-usage.dto'
import { UsageConcurrencyGranularity } from '../dto/usage-concurrency.dto'
import { BoxUsagePeriodArchive } from '../entities/box-usage-period-archive.entity'
import { TypedConfigService } from '../../config/typed-config.service'
import { FinalizedUsagePeriod, InvalidUsagePeriodError, toUsageEventDto } from '../usage-event'

/** Exported so the integration suite EXPLAINs the query the read runs. */
export const ARCHIVED_PERIODS_SQL = `SELECT "organizationId", "boxId", region, "startAt", "endAt", cpu, gpu, mem, disk
  FROM box_usage_periods_archive
  WHERE "boxId" = $1 AND "organizationId" = $2 ORDER BY "startAt"`

/**
 * Exported so the integration suite EXPLAINs it. The upper bound on `endAt` keeps a historical range from scanning
 * every later period: periods roll over after 24 hours, and the week of slack covers a stalled rollover job.
 */
export const ORGANIZATION_PERIODS_SQL = `SELECT "organizationId", "boxId", region, "startAt", "endAt", cpu, gpu, mem, disk
  FROM box_usage_periods_archive
  WHERE "organizationId" = $1 AND "endAt" > $2 AND "endAt" < $3 AND "startAt" < $4
  LIMIT $5`

const HOUR_MS = 60 * 60 * 1000
const DAY_MS = 24 * HOUR_MS
const LONGEST_PERIOD_MS = 7 * DAY_MS
const COMMERCE_REQUEST_TIMEOUT_MS = 2_000
const BUCKET_MS: Record<UsageConcurrencyGranularity, number> = {
  [UsageConcurrencyGranularity.HOUR]: HOUR_MS,
  [UsageConcurrencyGranularity.DAY]: DAY_MS,
}
// Same defaults and caps as Commerce's usage series, which the console charts beside this one.
const DEFAULT_RANGE_MS: Record<UsageConcurrencyGranularity, number> = {
  [UsageConcurrencyGranularity.HOUR]: DAY_MS,
  [UsageConcurrencyGranularity.DAY]: 30 * DAY_MS,
}
const MAX_RANGE_MS: Record<UsageConcurrencyGranularity, number> = {
  [UsageConcurrencyGranularity.HOUR]: 168 * HOUR_MS,
  [UsageConcurrencyGranularity.DAY]: 92 * DAY_MS,
}

type Prices = { cpu: number; mem: number; disk: number }
type ResourceHours = { cpu: number; mem: number; disk: number }

const noHours = (): ResourceHours => ({ cpu: 0, mem: 0, disk: 0 })
const round6 = (value: number) => Math.round(value * 1_000_000) / 1_000_000

function addHours(into: ResourceHours, period: BoxUsagePeriodDto, ms: number): void {
  into.cpu += (period.cpu * ms) / HOUR_MS
  into.mem += (period.memory_gib * ms) / HOUR_MS
  into.disk += (period.disk_gib * ms) / HOUR_MS
}

function toAmount(hours: ResourceHours, prices: Prices): UsageAmountDto {
  const cost = { cpu: hours.cpu * prices.cpu, memory: hours.mem * prices.mem, disk: hours.disk * prices.disk }
  return {
    cpuHours: round6(hours.cpu),
    memoryGibHours: round6(hours.mem),
    diskGibHours: round6(hours.disk),
    costCents: {
      cpu: round6(cost.cpu),
      memory: round6(cost.memory),
      disk: round6(cost.disk),
      total: round6(cost.cpu + cost.memory + cost.disk),
    },
  }
}

/** Lists one Box's archived usage periods. A period counts once the archive job has moved it. */
@Injectable()
export class BoxUsageService {
  private readonly logger = new Logger(BoxUsageService.name)

  constructor(
    @InjectRepository(BoxUsagePeriodArchive)
    private readonly archiveRepository: Repository<BoxUsagePeriodArchive>,
    private readonly configService: TypedConfigService,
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
   * One organization's archived usage in [from, to), per Box and per bucket, priced at Commerce's list prices.
   * Buckets start at `from` and the last one ends at `to`, like Commerce's usage series.
   */
  async getOrganizationUsage(organizationId: string, query: OrganizationUsageQueryDto): Promise<OrganizationUsageDto> {
    const { granularity } = query
    const now = new Date()
    // A browser clock a little ahead of ours should not fail the request.
    const to = !query.to || query.to > now ? now : query.to
    const from = query.from ?? new Date(to.getTime() - DEFAULT_RANGE_MS[granularity])
    const rangeMs = to.getTime() - from.getTime()
    if (rangeMs <= 0) throw new BadRequestException('Usage `from` must be earlier than `to`')
    if (rangeMs > MAX_RANGE_MS[granularity]) {
      throw new BadRequestException(
        `Usage ${granularity} range cannot exceed ${MAX_RANGE_MS[granularity] / HOUR_MS} hours`,
      )
    }

    // Prices first, so an unavailable Commerce fails the request before the database does any work.
    const prices = await this.usagePrices()
    const periods: FinalizedUsagePeriod[] = await this.archiveRepository.query(ORGANIZATION_PERIODS_SQL, [
      organizationId,
      from,
      new Date(to.getTime() + LONGEST_PERIOD_MS),
      to,
      USAGE_MAX_PERIODS + 1,
    ])
    if (periods.length > USAGE_MAX_PERIODS) throw new UnprocessableEntityException('Usage range has too many periods')

    const stepMs = BUCKET_MS[granularity]
    const total = noHours()
    const boxes = new Map<string, ResourceHours>()
    const buckets = Array.from({ length: Math.ceil(rangeMs / stepMs) }, noHours)
    for (const period of periods) {
      for (const billed of this.toDto(period)) {
        const start = Math.max(Date.parse(billed.start_at), from.getTime())
        const end = Math.min(Date.parse(billed.end_at), to.getTime())
        if (end <= start) continue
        const box = boxes.get(period.boxId) ?? noHours()
        boxes.set(period.boxId, box)
        addHours(total, billed, end - start)
        addHours(box, billed, end - start)
        for (
          let index = Math.floor((start - from.getTime()) / stepMs);
          from.getTime() + index * stepMs < end;
          index++
        ) {
          const bucketStart = Math.max(start, from.getTime() + index * stepMs)
          const bucketEnd = Math.min(end, from.getTime() + (index + 1) * stepMs)
          addHours(buckets[index], billed, bucketEnd - bucketStart)
        }
      }
    }
    if (boxes.size > USAGE_MAX_ITEMS) throw new UnprocessableEntityException('Usage range has too many boxes')

    return {
      from,
      to,
      granularity,
      total: toAmount(total, prices),
      boxes: [...boxes].map(([boxId, hours]) => ({ boxId, ...toAmount(hours, prices) })),
      buckets: buckets.map((hours, index) => ({
        from: new Date(from.getTime() + index * stepMs),
        to: new Date(Math.min(from.getTime() + (index + 1) * stepMs, to.getTime())),
        ...toAmount(hours, prices),
      })),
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

  /** Commerce's public list prices, in USD cents per unit-hour. */
  private async usagePrices(): Promise<Prices> {
    const baseUrl = this.configService.get('billingApiUrl')?.trim().replace(/\/+$/, '')
    if (!baseUrl) throw new ServiceUnavailableException('Usage prices are not configured')
    let data: unknown
    try {
      ;({ data } = await axios.get<unknown>(`${baseUrl}/usage-prices`, { timeout: COMMERCE_REQUEST_TIMEOUT_MS }))
    } catch (error) {
      this.logger.warn(`Commerce usage prices are unavailable: ${error instanceof Error ? error.message : error}`)
      throw new ServiceUnavailableException('Usage prices are unavailable')
    }
    const items: unknown = (data as { prices?: unknown } | null)?.prices
    const price = (code: string) => {
      const cents = Array.isArray(items) ? items.find((item) => item?.code === code)?.unitPriceCents : undefined
      if (typeof cents !== 'number' || !Number.isFinite(cents) || cents < 0) {
        throw new ServiceUnavailableException('Usage prices are invalid')
      }
      return cents
    }
    return { cpu: price('cpu'), mem: price('mem'), disk: price('disk') }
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
