/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, ExecutionContext, CanActivate, ForbiddenException, UnauthorizedException } from '@nestjs/common'
import { isProxyContext } from '../../common/interfaces/proxy-context.interface'

@Injectable()
export class ProxyGuard implements CanActivate {
  async canActivate(context: ExecutionContext): Promise<boolean> {
    const { user } = context.switchToHttp().getRequest()
    if (!user) throw new UnauthorizedException('Unauthorized')
    if (!isProxyContext(user)) {
      throw new ForbiddenException({ message: 'Proxy credentials required', code: 'permission_denied' })
    }
    return true
  }
}
