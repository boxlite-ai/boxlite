/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import {
  IsArray,
  IsBoolean,
  IsNumber,
  IsOptional,
  IsString,
  MaxLength,
  ValidateIf,
  ValidateNested,
} from 'class-validator'
import { Type } from 'class-transformer'

@ApiSchema({ name: 'RunnerHealthMetrics' })
export class RunnerHealthMetricsDto {
  @ApiProperty({
    description: 'Current CPU load average',
    example: 0.98,
  })
  @IsNumber()
  currentCpuLoadAverage: number

  @ApiProperty({
    description: 'Current CPU usage percentage',
    example: 45.5,
  })
  @IsNumber()
  currentCpuUsagePercentage: number

  @ApiProperty({
    description: 'Current memory usage percentage',
    example: 60.2,
  })
  @IsNumber()
  currentMemoryUsagePercentage: number

  @ApiProperty({
    description: 'Current disk usage percentage',
    example: 35.8,
  })
  @IsNumber()
  currentDiskUsagePercentage: number

  @ApiProperty({
    description: 'Currently allocated CPU cores',
    example: 8,
  })
  @IsNumber()
  currentAllocatedCpu: number

  @ApiProperty({
    description: 'Currently allocated memory in GiB',
    example: 16,
  })
  @IsNumber()
  currentAllocatedMemoryGiB: number

  @ApiProperty({
    description: 'Currently allocated disk in GiB',
    example: 100,
  })
  @IsNumber()
  currentAllocatedDiskGiB: number

  @ApiProperty({
    description: 'Number of started boxes',
    example: 10,
  })
  @IsNumber()
  currentStartedBoxes: number

  @ApiProperty({
    description: 'Total CPU cores on the runner',
    example: 8,
  })
  @IsNumber()
  cpu: number

  @ApiProperty({
    description: 'Total RAM in GiB on the runner',
    example: 16,
  })
  @IsNumber()
  memoryGiB: number

  @ApiProperty({
    description: 'Total disk space in GiB on the runner',
    example: 100,
  })
  @IsNumber()
  diskGiB: number
}

@ApiSchema({ name: 'RunnerServiceHealth' })
export class RunnerServiceHealthDto {
  @ApiProperty({
    description: 'Name of the service being checked',
    example: 'runner',
  })
  @IsString()
  serviceName: string

  @ApiProperty({
    description: 'Whether the service is healthy',
    example: false,
  })
  @IsBoolean()
  healthy: boolean

  @ApiPropertyOptional({
    description: 'Error reason if the service is unhealthy',
    example: 'Cannot connect to the runner',
  })
  @IsOptional()
  @IsString()
  errorReason?: string
}

@ApiSchema({
  name: 'RunnerDataDiskRef',
  description:
    'Cloud identity of the runner data disk. diskType names the backend so the API can tell expandable block disks from backends with a different resize path (e.g. Filestore); runners predating the field are treated as hyperdisk_balanced, the only type infra provisions today.',
})
export class RunnerDataDiskRefDto {
  @ApiProperty({
    description: 'Cloud provider of the data disk',
    example: 'gcp',
  })
  @IsString()
  provider: string

  @ApiProperty({
    description: 'Cloud project the data disk lives in',
    example: 'boxlite-prod-project',
  })
  @IsString()
  project: string

  @ApiProperty({
    description: 'Cloud zone the data disk lives in',
    example: 'us-central1-a',
  })
  @IsString()
  zone: string

  @ApiProperty({
    description: 'Name of the data disk, as the cloud API addresses it',
    example: 'boxlite-runner-data-host-1',
  })
  @IsString()
  diskName: string

  @ApiPropertyOptional({
    description:
      'Backend behind the identity (hyperdisk_balanced, filestore, ...). Omitted by runner binaries predating the field; the API then assumes hyperdisk_balanced, the only data disk infra provisions today.',
    example: 'hyperdisk_balanced',
  })
  @IsOptional()
  @IsString()
  diskType?: string
}

@ApiSchema({ name: 'RunnerHealthcheck' })
export class RunnerHealthcheckDto {
  @ApiPropertyOptional({ description: 'Runner runtime authorizes nested virtualization' })
  @ValidateIf((_object, value) => value !== undefined)
  @IsBoolean()
  nestedVirtualizationEnabled?: boolean

  @ApiPropertyOptional({ description: 'Runner preserves the guest privileged creation option' })
  @IsOptional()
  @IsBoolean()
  supportsPrivileged?: boolean

  @ApiPropertyOptional({
    description:
      'Capabilities the runner binary supports (e.g. "filestore"). Absent from runners predating capability reporting, which the API treats as supporting none of them',
    type: [String],
    example: ['filestore'],
  })
  @ValidateIf((_object, value) => value !== undefined)
  @IsArray()
  @IsString({ each: true })
  capabilities?: string[]

  @ApiPropertyOptional({
    description: 'Host CPU model reported by the runner for full-checkpoint compatibility visibility',
    example: 'Intel(R) Xeon(R) Platinum 8481C',
  })
  @IsOptional()
  @IsString()
  @MaxLength(255)
  cpuModel?: string

  @ApiPropertyOptional({
    description:
      'Normalized CPU feature fingerprint reported by the runner. Full checkpoints record this value and only restore onto runners reporting the same fingerprint.',
    example: 'x86_64:intel:6-143-8:avx512f',
  })
  @IsOptional()
  @IsString()
  @MaxLength(255)
  cpuFingerprint?: string

  @ApiPropertyOptional({
    description: 'Runner metrics',
    type: RunnerHealthMetricsDto,
  })
  @IsOptional()
  metrics?: RunnerHealthMetricsDto

  @ApiPropertyOptional({
    description: 'Health status of individual services on the runner',
    type: [RunnerServiceHealthDto],
  })
  @IsOptional()
  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => RunnerServiceHealthDto)
  serviceHealth?: RunnerServiceHealthDto[]

  @ApiPropertyOptional({
    description:
      'Cloud identity of the runner data disk. The runner reports it only while its own check confirms the device carries the BoxLite home, and omitting it clears any stored identity.',
    type: RunnerDataDiskRefDto,
  })
  @IsOptional()
  @ValidateNested()
  @Type(() => RunnerDataDiskRefDto)
  dataDiskRef?: RunnerDataDiskRefDto

  @ApiPropertyOptional({
    description: 'Runner domain',
    example: 'runner-123.boxlite.example.com',
  })
  @IsOptional()
  domain?: string

  @ApiPropertyOptional({
    description: 'Runner proxy URL',
    example: 'http://proxy.boxlite.example.com:8080',
  })
  @IsOptional()
  proxyUrl?: string

  @ApiPropertyOptional({
    description: 'Runner API URL',
    example: 'http://api.boxlite.example.com:8080',
  })
  @IsOptional()
  apiUrl?: string

  @ApiProperty({
    description: 'Runner app version',
    example: 'v0.0.0-dev',
  })
  @IsString()
  appVersion: string
}

@ApiSchema({ name: 'RunnerHealthcheckResponse' })
export class RunnerHealthcheckResponseDto {
  @ApiPropertyOptional({
    description:
      'The OCI refs of the curated images this deployment currently serves (env-overridable). A runner consumes this once for its startup image prewarm — pulling the refs into its local cache before the first boxes arrive; a curated rotation reaches an already-running runner only after its next restart. Omitted (control planes predating the field) or empty means nothing to prewarm.',
    type: [String],
    example: ['ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0'],
  })
  @IsOptional()
  @IsArray()
  @IsString({ each: true })
  curatedImageRefs?: string[]
}
