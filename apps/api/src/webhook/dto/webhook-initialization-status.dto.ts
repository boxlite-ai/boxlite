/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiSchema } from '@nestjs/swagger'
import type { ApplicationOut } from 'svix'

@ApiSchema({ name: 'WebhookInitializationStatus' })
export class WebhookInitializationStatusDto {
  @ApiProperty({
    description: 'Organization ID',
    example: '123e4567-e89b-12d3-a456-426614174000',
  })
  organizationId: string

  @ApiProperty({
    description: 'The ID of the Svix application',
    example: 'app_1234567890',
    nullable: true,
  })
  svixApplicationId?: string

  @ApiProperty({
    description: 'Compatibility field, always null',
    nullable: true,
  })
  lastError?: string

  @ApiProperty({
    description: 'Compatibility field, always zero',
    example: 0,
  })
  retryCount: number

  @ApiProperty({
    description: 'When the Svix application was created',
    example: '2023-01-01T00:00:00.000Z',
  })
  createdAt: string

  @ApiProperty({
    description: 'When the Svix application was last updated',
    example: '2023-01-01T00:00:00.000Z',
  })
  updatedAt: string

  static fromApplication(organizationId: string, application: ApplicationOut): WebhookInitializationStatusDto {
    return {
      organizationId,
      svixApplicationId: application.id,
      lastError: null,
      retryCount: 0,
      createdAt: application.createdAt.toISOString(),
      updatedAt: application.updatedAt.toISOString(),
    }
  }
}
