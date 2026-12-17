/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiSchema } from '@nestjs/swagger'
import { AuditLogDto } from './audit-log.dto'

@ApiSchema({ name: 'PaginatedAuditLogs' })
export class PaginatedAuditLogsDto {
  @ApiProperty({ type: [AuditLogDto] })
  items: AuditLogDto[]

  @ApiProperty()
  total: number

  @ApiProperty()
  page: number

  @ApiProperty()
  totalPages: number

  @ApiProperty({
    required: false,
    description:
      'True when more matching rows exist than the capped total reports; total is exact when this is false or absent',
  })
  hasMore?: boolean

  @ApiProperty({ required: false, description: 'Token for next page in cursor-based pagination' })
  nextToken?: string
}
