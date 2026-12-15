/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { IsNotEmpty, IsNumber, IsOptional, IsString, Matches } from 'class-validator'
import { ApiProperty, ApiSchema } from '@nestjs/swagger'
import { CreateRunnerDto } from '../../box/dto/create-runner.dto'

@ApiSchema({ name: 'AdminCreateRunner' })
export class AdminCreateRunnerDto extends CreateRunnerDto {
  @IsString()
  @IsNotEmpty()
  // `RunnerAuthGuard` drops any bearer token containing whitespace before it
  // ever reaches a lookup, so a whitespace-containing key could be created but
  // never authenticate; keep creation aligned with that admission rule.
  @Matches(/^\S+$/, { message: 'apiKey must not contain whitespace' })
  @ApiProperty()
  apiKey: string

  @IsString()
  @ApiProperty({
    description: 'The api version of the runner to create',
    pattern: '^(0|2)$',
    example: '2',
  })
  apiVersion: '0' | '2'

  @ApiProperty({
    required: false,
    description: 'The domain of the runner',
    example: 'runner1.example.com',
  })
  @IsString()
  @IsOptional()
  domain?: string

  @IsString()
  @ApiProperty({
    description: 'The API URL of the runner',
    example: 'https://api.runner1.example.com',
    required: false,
  })
  @IsOptional()
  apiUrl?: string

  @IsString()
  @ApiProperty({
    description: 'The proxy URL of the runner',
    example: 'https://proxy.runner1.example.com',
    required: false,
  })
  @IsOptional()
  proxyUrl?: string

  @IsNumber()
  @ApiProperty({
    description: 'The CPU capacity of the runner',
    example: 8,
    required: false,
  })
  @IsOptional()
  cpu?: number

  @IsNumber()
  @ApiProperty({
    description: 'The memory capacity of the runner in GiB',
    example: 16,
    required: false,
  })
  @IsOptional()
  memoryGiB?: number

  @IsNumber()
  @ApiProperty({
    description: 'The disk capacity of the runner in GiB',
    example: 100,
    required: false,
  })
  @IsOptional()
  diskGiB?: number
}
