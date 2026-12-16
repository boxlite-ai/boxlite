/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { AuditLogStorageAdapter } from '../interfaces/audit-storage.interface'
import { InjectRepository } from '@nestjs/typeorm'
import { AuditLog } from '../entities/audit-log.entity'
import { FindManyOptions, FindOptionsWhere, In, Repository } from 'typeorm'
import { PaginatedList } from '../../common/interfaces/paginated-list.interface'
import { AuditLogFilter } from '../interfaces/audit-filter.interface'
import { createRangeFilter } from '../../common/utils/range-filter'
import { USER_VISIBLE_AUDIT_EVENTS } from '../constants/user-visible-audit-events'

/** The dashboard's offset pagination never addresses rows past this bound, so exact totals beyond it are unread. */
const AUDIT_TOTAL_BOUND = 10_000

export class AuditTypeormStorageAdapter implements AuditLogStorageAdapter {
  private readonly logger = new Logger(AuditTypeormStorageAdapter.name)

  constructor(
    @InjectRepository(AuditLog)
    private readonly auditLogRepository: Repository<AuditLog>,
  ) {}

  async write(auditLogs: AuditLog[]): Promise<void> {
    throw new Error('Typeorm adapter does not support writing audit logs.')
  }

  async getAllLogs(page?: number, limit = 1000, filters?: AuditLogFilter): Promise<PaginatedList<AuditLog>> {
    const options: FindManyOptions<AuditLog> = {
      order: {
        createdAt: 'DESC',
      },
      skip: (page - 1) * limit,
      take: limit,
      where: {
        createdAt: createRangeFilter(filters?.from, filters?.to),
      },
    }

    return this.findWithCappedTotal(page, limit, options)
  }

  async getOrganizationLogs(
    organizationId: string,
    page?: number,
    limit = 1000,
    filters?: AuditLogFilter,
  ): Promise<PaginatedList<AuditLog>> {
    const where = organizationLogsWhere(organizationId, filters)
    if (where.length === 0) {
      return { items: [], total: 0, page, totalPages: 0 }
    }

    const options: FindManyOptions<AuditLog> = {
      order: {
        createdAt: 'DESC',
      },
      skip: (page - 1) * limit,
      take: limit,
      where,
    }

    return this.findWithCappedTotal(page, limit, options)
  }

  // findAndCount counts every matching row before returning a page; on the
  // production audit table that aggregate alone ran ~8s per unfiltered list.
  // The reader-facing pagination stops at AUDIT_TOTAL_BOUND, so counting past
  // the bound serves no one: keep the total exact while it is within the
  // bound and pin it to the bound beyond that.
  private async findWithCappedTotal(
    page: number | undefined,
    limit: number,
    options: FindManyOptions<AuditLog>,
  ): Promise<PaginatedList<AuditLog>> {
    const [items, counted] = await Promise.all([this.auditLogRepository.find(options), this.cappedTotal(options.where)])

    return {
      items,
      total: counted.total,
      hasMore: counted.hasMore,
      page,
      totalPages: Math.ceil(counted.total / limit),
    }
  }

  private async cappedTotal(where: FindManyOptions<AuditLog>['where']): Promise<{ total: number; hasMore: boolean }> {
    const bounded = await this.auditLogRepository.manager
      .createQueryBuilder()
      .select('count(*)::int', 'total')
      .from(
        (sub) =>
          sub
            .from(AuditLog, 'AuditLog')
            .setFindOptions({ where })
            .select('1')
            .limit(AUDIT_TOTAL_BOUND + 1),
        'bounded',
      )
      .getRawOne<{ total: number }>()
    const count = Number(bounded?.total ?? 0)
    return { total: Math.min(count, AUDIT_TOTAL_BOUND), hasMore: count > AUDIT_TOTAL_BOUND }
  }
}

/** OR-ed conditions for one organization's logs; empty when no event can match. */
function organizationLogsWhere(organizationId: string, filters?: AuditLogFilter): FindOptionsWhere<AuditLog>[] {
  const base: FindOptionsWhere<AuditLog> = {
    organizationId,
    createdAt: createRangeFilter(filters?.from, filters?.to),
    ...(filters?.targetType !== undefined && { targetType: filters.targetType }),
    ...(filters?.targetId !== undefined && { targetId: filters.targetId }),
    ...(filters?.action !== undefined && { action: filters.action }),
  }
  if (!filters?.userVisible) {
    return [base]
  }

  return Object.entries(USER_VISIBLE_AUDIT_EVENTS).flatMap(([targetType, actions]) => {
    const shown = actions.filter((action) => filters.action === undefined || filters.action === action)
    if (shown.length === 0 || (filters.targetType !== undefined && filters.targetType !== targetType)) return []
    return [{ ...base, targetType, action: In(shown) }]
  })
}
