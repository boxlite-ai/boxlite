/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { IsString, MaxLength } from 'class-validator'
import type { CallbackState } from '../entities/organization-webhook.entity'

@ApiSchema({ name: 'SaveWebhookCallback' })
export class SaveWebhookCallbackDto {
  @ApiProperty({ example: 'https://events.example.com/boxlite', maxLength: 2048 })
  @IsString()
  @MaxLength(2048)
  url: string
}

@ApiSchema({ name: 'WebhookCallback' })
export class WebhookCallbackDto {
  @ApiProperty({ enum: ['unconfigured', 'pending', 'active', 'failed', 'conflict'], type: String })
  status: CallbackState | 'unconfigured'

  @ApiProperty({ type: String, nullable: true, description: 'Requested callback URL, or null when unavailable.' })
  url: string | null

  @ApiPropertyOptional({ description: 'Last confirmed URL while an update is pending or failed.' })
  appliedUrl?: string

  @ApiPropertyOptional()
  lastErrorCode?: string

  @ApiPropertyOptional()
  revision?: number

  @ApiPropertyOptional()
  updatedAt?: Date
}

@ApiSchema({ name: 'WebhookCallbackTest' })
export class WebhookCallbackTestDto {
  @ApiProperty()
  testId: string

  @ApiProperty({ enum: ['pending', 'success', 'failed'], type: String })
  status: 'pending' | 'success' | 'failed'

  @ApiPropertyOptional()
  httpStatus?: number

  @ApiPropertyOptional()
  durationMs?: number
}

@ApiSchema({ name: 'WebhookSigningSecret' })
export class WebhookSigningSecretDto {
  @ApiProperty()
  key: string
}
