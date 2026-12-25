/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { IsBoolean, IsNotEmpty, IsOptional, IsString } from 'class-validator'

@ApiSchema({ name: 'MountRequest' })
export class MountRequestDto {
  @IsOptional()
  @IsString()
  @ApiPropertyOptional({
    description: 'Host directory path (local runtime only; rejected in cloud)',
  })
  source?: string

  @IsOptional()
  @IsString()
  @ApiPropertyOptional({
    description: 'Managed volume ID or name',
    example: 'my-volume',
  })
  managed_volume?: string

  @IsOptional()
  @IsString()
  @ApiPropertyOptional({
    description: 'Optional relative subdirectory within the volume',
    example: 'team/app',
  })
  sub_path?: string

  @IsString()
  @IsNotEmpty()
  @ApiProperty({
    description: 'Absolute mount target path inside the container',
    example: '/mnt/data',
  })
  target: string

  @IsOptional()
  @IsBoolean()
  @ApiPropertyOptional({
    description: 'Mount read-only (default false)',
    example: false,
  })
  read_only?: boolean
}

@ApiSchema({ name: 'MountInfo' })
export class MountInfoDto {
  @ApiProperty({
    description: 'Host directory path when bound from host (empty string for managed volumes)',
    example: '',
  })
  source: string

  @ApiPropertyOptional({
    description: 'Canonical managed volume ID',
    example: '53b2fe0a-0a0d-4ae1-936c-3d8ff5ac54aa',
  })
  managed_volume?: string

  @ApiPropertyOptional({
    description: 'Relative subdirectory within the volume',
    example: 'team/app',
  })
  sub_path?: string

  @ApiProperty({
    description: 'Absolute mount target path inside the container',
    example: '/mnt/data',
  })
  target: string

  @ApiProperty({
    description: 'Whether the mount is read-only',
    example: false,
  })
  read_only: boolean

  @ApiProperty({
    description: 'Mount delivery state',
    enum: ['configured', 'preparing', 'mounted', 'detaching'],
    example: 'mounted',
  })
  state: 'configured' | 'preparing' | 'mounted' | 'detaching'
}

@ApiSchema({ name: 'ListMountsResponse' })
export class ListMountsResponseDto {
  @ApiProperty({ type: [MountInfoDto] })
  mounts: MountInfoDto[]
}

export class MountTargetQueryDto {
  @IsString()
  @IsNotEmpty()
  target: string
}
