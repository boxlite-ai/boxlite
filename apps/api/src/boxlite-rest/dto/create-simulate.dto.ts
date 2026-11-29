/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiPropertyOptional } from '@nestjs/swagger'
import { IsBoolean, IsOptional } from 'class-validator'
import { CreateBoxDto } from './create-box.dto'

export class CreateSimulateDto extends CreateBoxDto {
  @ApiPropertyOptional({ description: 'Skip all create-read simulation work', default: false })
  @IsOptional()
  @IsBoolean()
  emtpy_exec?: boolean
}
