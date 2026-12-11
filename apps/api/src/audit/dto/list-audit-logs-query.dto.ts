/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { PageNumber } from '../../common/decorators/page-number.decorator'
import { PageLimit } from '../../common/decorators/page-limit.decorator'
import { IsBoolean, IsDate, IsOptional, IsString } from 'class-validator'
import { Transform, Type } from 'class-transformer'

@ApiSchema({ name: 'ListAuditLogsQuery' })
export class ListAuditLogsQueryDto {
  @PageNumber(1)
  page = 1

  @PageLimit(100)
  limit = 100

  @ApiPropertyOptional({ type: String, format: 'date-time', description: 'From date (ISO 8601 format)' })
  @IsOptional()
  @Type(() => Date)
  @IsDate()
  from?: Date

  @ApiPropertyOptional({ type: String, format: 'date-time', description: 'To date (ISO 8601 format)' })
  @IsOptional()
  @Type(() => Date)
  @IsDate()
  to?: Date

  @ApiPropertyOptional({
    type: String,
    description: 'Token for cursor-based pagination. When provided, takes precedence over page parameter.',
  })
  @IsOptional()
  @IsString()
  nextToken?: string
}

@ApiSchema({ name: 'ListOrganizationAuditLogsQuery' })
export class ListOrganizationAuditLogsQueryDto extends ListAuditLogsQueryDto {
  @ApiPropertyOptional({
    type: Boolean,
    description: 'Return only the events shown in the console Audit Logs',
  })
  @IsOptional()
  // Only the literals map to booleans; anything else stays a string and fails @IsBoolean.
  @Transform(({ value }) => (value === 'true' ? true : value === 'false' ? false : value))
  @IsBoolean()
  userVisible?: boolean

  @ApiPropertyOptional({ type: String, description: 'Return only events on this target type, such as box' })
  @IsOptional()
  @IsString()
  targetType?: string

  @ApiPropertyOptional({ type: String, description: 'Return only events on this target ID' })
  @IsOptional()
  @IsString()
  targetId?: string

  @ApiPropertyOptional({ type: String, description: 'Return only events with this action, such as delete' })
  @IsOptional()
  @IsString()
  action?: string
}
