/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { IsInt, IsNumber, IsOptional, Max, Min } from 'class-validator'

@ApiSchema({ name: 'ResizeBoxRequest' })
export class ResizeBoxDto {
  @IsOptional()
  @IsNumber()
  @Min(0.01)
  @Max(64)
  @ApiPropertyOptional({
    description: 'Target CPU cores (fractional allowed)',
    example: 4,
  })
  cpus?: number

  @IsOptional()
  @IsInt()
  @Min(128)
  @Max(2147483647)
  @ApiPropertyOptional({
    type: 'integer',
    description: 'Target memory in MiB',
    example: 2048,
  })
  memory_mib?: number

  @IsOptional()
  @IsInt()
  @Min(1)
  @Max(1024)
  @ApiPropertyOptional({
    type: 'integer',
    description: 'Target root disk size in GiB (grow only)',
    example: 20,
  })
  disk_size_gb?: number
}

@ApiSchema({ name: 'BoxResourcesResponse' })
export class BoxResourcesResponseDto {
  @ApiProperty({
    type: 'integer',
    description: 'Current root disk capacity in GiB',
    example: 20,
  })
  disk_size_gb: number

  @ApiPropertyOptional({
    description: 'Current allocated CPU cores',
    example: 4,
  })
  cpus?: number

  @ApiPropertyOptional({
    type: 'integer',
    description: 'Online CPU hotplug ceiling',
    example: 8,
  })
  max_cpus?: number

  @ApiPropertyOptional({
    type: 'integer',
    description: 'Current allocated memory in MiB',
    example: 2048,
  })
  memory_mib?: number

  @ApiPropertyOptional({
    type: 'integer',
    description: 'Requested memory target in MiB',
    example: 2048,
  })
  requested_memory_mib?: number

  @ApiPropertyOptional({
    type: 'integer',
    description: 'Virtio-mem plugged hotplug memory in MiB',
    example: 1024,
  })
  plugged_hotplug_memory_mib?: number

  @ApiPropertyOptional({
    type: 'integer',
    description: 'Pending memory target in MiB if not yet converged',
    example: 2048,
  })
  pending_memory_mib?: number
}
