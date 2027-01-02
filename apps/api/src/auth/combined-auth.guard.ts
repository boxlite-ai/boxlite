/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, HttpStatus, Injectable, Logger, UnauthorizedException } from '@nestjs/common'
import { AuthGuard } from '@nestjs/passport'
import { MCP_DELEGATION_STRATEGY } from './mcp-delegation'
import { SERVICE_IDENTITY_STRATEGY } from './service-identity.strategy'

/**
 * Main authentication guard for the application.
 *
 * Strategies are tried in array order.
 * On first success, the rest are skipped. `mcp-delegation` goes first: it admits
 * only a request the MCP endpoint injected in-process (see `McpDelegation`) and
 * fails through to the token strategies for everything else. `service-identity`
 * precedes the other two because it alone decides the tokens it claims.
 *
 * `handleRequest` is invoked once — either when a strategy succeeds or when all strategies fail.
 * A strategy's processing errors reach the exception filter. Credential refusals
 * share a generic 401.
 *
 * The generic reply is deliberate: a caller must not learn which strategy rejected it or why,
 * so a wrong key and an unknown key are indistinguishable.
 */
@Injectable()
export class CombinedAuthGuard extends AuthGuard([
  MCP_DELEGATION_STRATEGY,
  SERVICE_IDENTITY_STRATEGY,
  'api-key',
  'jwt',
]) {
  private readonly logger = new Logger(CombinedAuthGuard.name)

  handleRequest(err: any, user: any, info?: unknown) {
    if (err && !(err instanceof UnauthorizedException)) throw err
    // passport-jwt fails its strategy with whatever the JWKS provider hands back,
    // so a strategy's own HTTP answer arrives here among the failures.
    const failures = Array.isArray(info) ? info : [info]
    const answer = failures.find(
      (failure) => failure instanceof HttpException && failure.getStatus() !== HttpStatus.UNAUTHORIZED,
    )
    if (answer) throw answer
    if (err || !user) {
      this.logger.debug('Authentication failed', { err, user })
      throw new UnauthorizedException({ message: 'Invalid credentials', code: 'unauthenticated' })
    }

    return user
  }
}
