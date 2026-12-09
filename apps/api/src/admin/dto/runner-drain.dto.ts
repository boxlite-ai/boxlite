// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0
import { ApiProperty } from '@nestjs/swagger'
import { IsBoolean } from 'class-validator'

export class UpdateDrainDto {
  @ApiProperty() @IsBoolean() draining: boolean
}

class DrainBoxDto {
  @ApiProperty() boxId: string
  @ApiProperty() state: string
  @ApiProperty({ type: String, nullable: true }) reason: string | null
}

export class DrainStatusDto {
  @ApiProperty() draining: boolean
  @ApiProperty({ type: [DrainBoxDto] }) boxes: DrainBoxDto[]
}
