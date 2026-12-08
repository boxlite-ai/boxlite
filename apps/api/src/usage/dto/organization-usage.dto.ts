/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiPropertyOptional } from '@nestjs/swagger'
import { Type } from 'class-transformer'
import { IsDate, IsEnum, IsOptional } from 'class-validator'
import { UsageConcurrencyGranularity } from './usage-concurrency.dto'

export class OrganizationUsageQueryDto {
  @ApiPropertyOptional({
    type: String,
    format: 'date-time',
    description: 'Start of the range. Defaults to 30 days (day) or 24 hours (hour) before `to`.',
  })
  @IsOptional()
  @Type(() => Date)
  @IsDate()
  from?: Date

  @ApiPropertyOptional({
    type: String,
    format: 'date-time',
    description: 'Exclusive end of the range. Defaults to, and is clamped to, the current time.',
  })
  @IsOptional()
  @Type(() => Date)
  @IsDate()
  to?: Date

  @ApiPropertyOptional({
    enum: UsageConcurrencyGranularity,
    default: UsageConcurrencyGranularity.DAY,
    description: 'Width of each bucket, counted from `from`.',
  })
  @IsOptional()
  @IsEnum(UsageConcurrencyGranularity)
  granularity = UsageConcurrencyGranularity.DAY
}

/** List-price cost in USD cents, fractional. */
export class UsageCostDto {
  @ApiProperty()
  cpu: number

  @ApiProperty()
  memory: number

  @ApiProperty()
  disk: number

  @ApiProperty()
  total: number
}

export class UsageAmountDto {
  @ApiProperty({ description: 'vCPU-hours' })
  cpuHours: number

  @ApiProperty({ description: 'GiB-hours' })
  memoryGibHours: number

  @ApiProperty({ description: 'GiB-hours' })
  diskGibHours: number

  @ApiProperty({ type: UsageCostDto })
  costCents: UsageCostDto
}

export class OrganizationBoxUsageDto extends UsageAmountDto {
  @ApiProperty()
  boxId: string
}

export class OrganizationUsageBucketDto extends UsageAmountDto {
  @ApiProperty({ type: String, format: 'date-time' })
  from: Date

  @ApiProperty({ type: String, format: 'date-time' })
  to: Date
}

export class OrganizationUsageDto {
  @ApiProperty({ type: String, format: 'date-time' })
  from: Date

  @ApiProperty({ type: String, format: 'date-time' })
  to: Date

  @ApiProperty({ enum: UsageConcurrencyGranularity })
  granularity: UsageConcurrencyGranularity

  @ApiProperty({ type: UsageAmountDto })
  total: UsageAmountDto

  @ApiProperty({ type: [OrganizationBoxUsageDto], description: 'Boxes with archived usage in the range.' })
  boxes: OrganizationBoxUsageDto[]

  @ApiProperty({ type: [OrganizationUsageBucketDto] })
  buckets: OrganizationUsageBucketDto[]
}
