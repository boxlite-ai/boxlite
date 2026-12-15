/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { IsNotEmpty, IsString } from 'class-validator'
import { INSUFFICIENT_BALANCE_CODE, INSUFFICIENT_BALANCE_MESSAGE } from '../errors/insufficient-balance.error'

@ApiSchema({ name: 'CreateAttachTicket' })
export class CreateAttachTicketDto {
  @ApiProperty({ description: 'The execution the ticket may attach to' })
  @IsString()
  @IsNotEmpty()
  executionId: string
}

@ApiSchema({ name: 'AttachError' })
class AttachErrorDto {
  @ApiProperty()
  code: string

  @ApiProperty()
  message: string
}

@ApiSchema({ name: 'AttachTicket' })
export class AttachTicketDto {
  @ApiProperty({ description: 'Single-use credential for the attach WebSocket, sent as its `ticket` query parameter' })
  ticket: string

  @ApiProperty({ description: 'Seconds until the ticket expires', example: 30 })
  expiresIn: number

  @ApiPropertyOptional({
    type: AttachErrorDto,
    description: 'Current reason an attach handshake would be refused',
    example: { code: INSUFFICIENT_BALANCE_CODE, message: INSUFFICIENT_BALANCE_MESSAGE },
  })
  attachError?: AttachErrorDto
}
