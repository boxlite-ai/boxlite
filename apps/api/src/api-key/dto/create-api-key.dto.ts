/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { IsArray, IsDate, IsIn, IsNotEmpty, IsOptional, IsString, ValidateIf } from 'class-validator'
import { ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { BASE_RESOURCE_PERMISSIONS, ProxyPermissionsDto } from '../../organization/dto/proxy-permissions.dto'
import { Type } from 'class-transformer'

@ApiSchema({ name: 'CreateApiKey' })
export class CreateApiKeyDto extends ProxyPermissionsDto {
  @ApiProperty({
    description: 'The name of the API key',
    example: 'My API Key',
    required: true,
  })
  @IsNotEmpty()
  @IsString()
  name: string

  @ApiPropertyOptional({
    description:
      'Omitting permissions requests all standard permissions and enabled App Hosting permissions. Only a signed-in organization owner can explicitly grant write:webhooks. The caller must be allowed to grant every requested permission.',
    enum: BASE_RESOURCE_PERMISSIONS,
    isArray: true,
  })
  @ValidateIf((_object, value) => value !== undefined)
  @IsArray()
  @IsIn(BASE_RESOURCE_PERMISSIONS, { each: true })
  permissions?: OrganizationResourcePermission[]

  @ApiPropertyOptional({
    description: 'When the API key expires',
    example: '2025-06-09T12:00:00.000Z',
    nullable: true,
  })
  @IsOptional()
  @Type(() => Date)
  @IsDate()
  expiresAt?: Date
}
