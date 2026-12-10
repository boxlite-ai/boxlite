/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiPropertyOptional } from '@nestjs/swagger'
import { Type } from 'class-transformer'
import { IsDate, IsEnum, IsInt, IsOptional, IsString, Max, MaxLength, Min } from 'class-validator'

export enum OrganizationUsageSortBy {
  CPU_HOURS = 'cpuHours',
  MEMORY_GIB_HOURS = 'memoryGibHours',
  DISK_GIB_HOURS = 'diskGibHours',
}

export enum OrganizationUsageSortOrder {
  ASC = 'asc',
  DESC = 'desc',
}

export class OrganizationUsageQueryDto {
  @ApiPropertyOptional({
    type: String,
    format: 'date-time',
    description: 'Inclusive start of the range. Defaults to 30 days before `to`.',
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
    enum: OrganizationUsageSortBy,
    default: OrganizationUsageSortBy.CPU_HOURS,
    description: 'Metric used to order Boxes.',
  })
  @IsOptional()
  @IsEnum(OrganizationUsageSortBy)
  sortBy?: OrganizationUsageSortBy

  @ApiPropertyOptional({
    enum: OrganizationUsageSortOrder,
    default: OrganizationUsageSortOrder.DESC,
    description: 'Sort direction.',
  })
  @IsOptional()
  @IsEnum(OrganizationUsageSortOrder)
  sortOrder?: OrganizationUsageSortOrder

  @ApiPropertyOptional({
    type: 'integer',
    minimum: 1,
    default: 1,
    description: '1-based page number.',
  })
  @IsOptional()
  @Type(() => Number)
  @IsInt()
  @Min(1)
  page?: number

  @ApiPropertyOptional({
    type: 'integer',
    minimum: 1,
    maximum: 100,
    default: 20,
    description: 'Maximum number of Boxes to return per page.',
  })
  @IsOptional()
  @Type(() => Number)
  @IsInt()
  @Min(1)
  @Max(100)
  pageSize?: number

  @ApiPropertyOptional({
    type: String,
    maxLength: 200,
    description: 'Optional Box ID filter.',
  })
  @IsOptional()
  @IsString()
  @MaxLength(200)
  boxId?: string
}

export class UsageAmountDto {
  @ApiProperty({ description: 'vCPU-hours' })
  cpuHours: number

  @ApiProperty({ description: 'GiB-hours' })
  memoryGibHours: number

  @ApiProperty({ description: 'GiB-hours' })
  diskGibHours: number
}

export class OrganizationUsageTotalDto extends UsageAmountDto {
  @ApiProperty({ type: 'integer', minimum: 0, description: 'Number of Boxes with archived usage in the range.' })
  boxCount: number
}

export class OrganizationBoxUsageDto extends UsageAmountDto {
  @ApiProperty()
  boxId: string
}

export class OrganizationUsageDto {
  @ApiProperty({ type: String, format: 'date-time' })
  from: Date

  @ApiProperty({ type: String, format: 'date-time' })
  to: Date

  @ApiProperty({ type: 'integer', minimum: 1 })
  page: number

  @ApiProperty({ type: 'integer', minimum: 1, maximum: 100 })
  pageSize: number

  @ApiProperty({ type: OrganizationUsageTotalDto })
  total: OrganizationUsageTotalDto

  @ApiProperty({ type: [OrganizationBoxUsageDto], description: 'Page of Boxes with archived usage in the range.' })
  items: OrganizationBoxUsageDto[]
}
