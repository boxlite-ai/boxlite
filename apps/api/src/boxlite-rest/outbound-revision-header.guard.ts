/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { CanActivate, ExecutionContext, Injectable } from '@nestjs/common'
import type { Request } from 'express'
import { validateHostedOutboundHeaders } from './request-replay-policy'

/** Reject unsupported headers before idempotency replay can return a stored response. */
@Injectable()
export class OutboundRevisionHeaderGuard implements CanActivate {
  canActivate(context: ExecutionContext): boolean {
    const { headers } = context.switchToHttp().getRequest<Request>()
    validateHostedOutboundHeaders(headers)
    return true
  }
}
