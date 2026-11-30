/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, NotFoundException } from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { Repository } from 'typeorm'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { isBoxId } from '../../box/utils/box-id.util'
import { BoxUsageDto, BoxUsageLineDto } from '../dto/box-usage.dto'
import { BoxUsagePeriodArchive } from '../entities/box-usage-period-archive.entity'
import { billingMemoryString, InvalidUsagePeriodError, quantityString } from '../usage-event'

type ArchivedPeriod = Pick<BoxUsagePeriodArchive, 'startAt' | 'endAt' | 'cpu' | 'gpu' | 'mem' | 'disk'>

// Same items, units and quantity encoding as the usage export, so a line matches what was billed.
const LINE_DEFINITIONS: [
  keyof ArchivedPeriod,
  BoxUsageLineDto['item'],
  BoxUsageLineDto['unit'],
  typeof quantityString,
][] = [
  ['cpu', 'cpu', 'vcpu_second', quantityString],
  ['gpu', 'gpu', 'gpu_second', quantityString],
  ['mem', 'memory', 'gib_second', billingMemoryString],
  ['disk', 'disk', 'gib_second', quantityString],
]

/** Exported so the integration suite EXPLAINs the query the read runs. */
export const ARCHIVED_PERIODS_SQL = `SELECT "startAt", "endAt", cpu, gpu, mem, disk FROM box_usage_periods_archive
  WHERE "boxId" = $1 AND "organizationId" = $2`

/** `units` / 10^`scale` as decimal text, without trailing zeros. */
function decimalText(units: bigint, scale: number): string {
  if (scale === 0) return units.toString()
  const digits = units.toString().padStart(scale + 1, '0')
  return `${digits.slice(0, -scale)}.${digits.slice(-scale)}`.replace(/0+$/, '').replace(/\.$/, '')
}

/**
 * `quantity` × milliseconds / 1000 as exact decimal text.
 *
 * @example unitSeconds('0.5', 1500) === '0.75'
 */
export function unitSeconds(quantity: string, milliseconds: number): string {
  const [whole, fraction = ''] = quantity.split('.')
  return decimalText(BigInt(whole + fraction) * BigInt(milliseconds), fraction.length + 3)
}

/**
 * The exact sum of two non-negative decimal texts.
 *
 * @example addDecimals('0.75', '15') === '15.75'
 */
export function addDecimals(left: string, right: string): string {
  const [leftWhole, leftFraction = ''] = left.split('.')
  const [rightWhole, rightFraction = ''] = right.split('.')
  const scale = Math.max(leftFraction.length, rightFraction.length)
  const units = (whole: string, fraction: string) => BigInt(whole + fraction.padEnd(scale, '0'))
  return decimalText(units(leftWhole, leftFraction) + units(rightWhole, rightFraction), scale)
}

/** Totals one Box's archived usage periods per item. A period counts once the archive job has moved it. */
@Injectable()
export class BoxUsageService {
  private readonly logger = new Logger(BoxUsageService.name)

  constructor(
    @InjectRepository(BoxUsagePeriodArchive)
    private readonly archiveRepository: Repository<BoxUsagePeriodArchive>,
  ) {}

  async getUsage(boxId: string, organizationId: string): Promise<BoxUsageDto> {
    if (!isBoxId(boxId) || organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) throw this.notFound(boxId)

    const periods: ArchivedPeriod[] = await this.archiveRepository.query(ARCHIVED_PERIODS_SQL, [boxId, organizationId])
    // Archived periods outlive the Box row, so the row is only asked when there are none.
    if (periods.length === 0 && !(await this.ownsBox(boxId, organizationId))) throw this.notFound(boxId)

    const totals = new Map<BoxUsageLineDto['item'], string>()
    for (const period of periods) {
      for (const [item, quantity] of this.quantities(boxId, period)) {
        totals.set(item, addDecimals(totals.get(item) ?? '0', quantity))
      }
    }
    return {
      box_id: boxId,
      lines: LINE_DEFINITIONS.flatMap(([, item, unit]) => {
        const quantity = totals.get(item)
        return quantity ? [{ item, quantity, unit }] : []
      }),
    }
  }

  /** Each item's quantity in one period, leaving out zeros; none when the export would refuse the period. */
  private quantities(boxId: string, period: ArchivedPeriod): [BoxUsageLineDto['item'], string][] {
    const milliseconds = period.endAt.getTime() - period.startAt.getTime()
    if (!(milliseconds > 0)) return []
    try {
      return LINE_DEFINITIONS.flatMap(([column, item, , encode]) => {
        const quantity = unitSeconds(encode(period[column] as number, column), milliseconds)
        return quantity === '0' ? [] : [[item, quantity] as [BoxUsageLineDto['item'], string]]
      })
    } catch (error) {
      if (!(error instanceof InvalidUsagePeriodError)) throw error
      // The export blocks the same period, so it is never billed either.
      this.logger.warn(`Skipping an unexportable usage period of box ${boxId}: ${error.message}`)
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
