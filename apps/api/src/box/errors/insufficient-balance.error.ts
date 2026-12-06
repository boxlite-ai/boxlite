/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ForbiddenException } from '@nestjs/common'

export const INSUFFICIENT_BALANCE_CODE = 'insufficient_balance'
export const INSUFFICIENT_BALANCE_MESSAGE = '余额不足请充值'

export class InsufficientBalanceError extends ForbiddenException {
  constructor() {
    super({ error: 'Forbidden', code: INSUFFICIENT_BALANCE_CODE, message: INSUFFICIENT_BALANCE_MESSAGE })
  }
}
