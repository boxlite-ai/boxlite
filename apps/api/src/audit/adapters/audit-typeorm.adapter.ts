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

    const [items, total] = await this.auditLogRepository.findAndCount(options)

    return {
      items,
      total,
      page: page,
      totalPages: Math.ceil(total / limit),
    }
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

    const [items, total] = await this.auditLogRepository.findAndCount(options)

    return {
      items,
      total,
      page: page,
      totalPages: Math.ceil(total / limit),
    }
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
