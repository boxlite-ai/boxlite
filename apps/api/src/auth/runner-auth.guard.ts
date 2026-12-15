/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, CanActivate, ExecutionContext, Logger, UnauthorizedException } from '@nestjs/common'
import { ModuleRef } from '@nestjs/core'
import { isRunnerContext } from '../common/interfaces/runner-context.interface'
import { getAuthContext } from './get-auth-context'
import { ApiKeyStrategy } from './api-key.strategy'

@Injectable()
export class RunnerAuthGuard implements CanActivate {
  private readonly logger = new Logger(RunnerAuthGuard.name)

  constructor(private readonly moduleRef: ModuleRef) {}

  async canActivate(context: ExecutionContext): Promise<boolean> {
    const request = context.switchToHttp().getRequest()
    if (!request.user) {
      const authorization = request.headers.authorization
      const match = typeof authorization === 'string' ? /^bearer\s+/i.exec(authorization) : null
      const token = match ? authorization.slice(match[0].length) : ''
      if (!token || /\s/.test(token)) throw new UnauthorizedException('Invalid credentials')
      const strategy = this.moduleRef.get(ApiKeyStrategy, { strict: false })
      request.user = await strategy.validateRunner(token)
      if (!request.user) throw new UnauthorizedException('Invalid credentials')
    }
    // Throws if not runner context
    getAuthContext(context, isRunnerContext)
    return true
  }
}
