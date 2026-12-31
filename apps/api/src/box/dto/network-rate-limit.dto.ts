/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { IsInt, IsOptional, Max, Min, ValidatorConstraint } from 'class-validator'
import { MAX_SAFE_NETWORK_RATE_LIMIT } from '../services/per-box-limits'

// The validator is made per spelling so a public entry cannot be probed with
// the other one: every platform-only field, in either case, is a refusal.
function onlyFieldsConstraint(name: string, allowed: readonly string[]) {
  @ValidatorConstraint({ name, async: false })
  class OnlyFieldsConstraint {
    validate(value: unknown): boolean {
      return (
        typeof value === 'object' &&
        value !== null &&
        !Array.isArray(value) &&
        Object.keys(value).every((key) => allowed.includes(key))
      )
    }

    defaultMessage(): string {
      return 'network rate limit contains unsupported fields'
    }
  }
  return OnlyFieldsConstraint
}

export const CamelCaseBandwidthOnly = onlyFieldsConstraint('camelCaseBandwidthOnly', ['txKbps', 'rxKbps'])
export const SnakeCaseBandwidthOnly = onlyFieldsConstraint('snakeCaseBandwidthOnly', ['tx_kbps', 'rx_kbps'])

/** The bandwidth a caller may ask for or read back. */
@ApiSchema({ name: 'NetworkRateLimit' })
export class NetworkRateLimitDto {
  @ApiPropertyOptional({ description: 'Guest-to-internet bandwidth limit in kilobits per second' })
  @IsOptional()
  @IsInt()
  @Min(0)
  @Max(MAX_SAFE_NETWORK_RATE_LIMIT)
  txKbps?: number

  @ApiPropertyOptional({ description: 'Internet-to-guest bandwidth limit in kilobits per second' })
  @IsOptional()
  @IsInt()
  @Min(0)
  @Max(MAX_SAFE_NETWORK_RATE_LIMIT)
  rxKbps?: number
}
