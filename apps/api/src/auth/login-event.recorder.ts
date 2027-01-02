/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { recordBusinessEvent } from '../common/utils/business-event.util'
import { Context } from '../common/context/context'

/** Set by the Auth0 login policy: false when the token came from a renewal or an existing session. */
const NEW_SIGN_IN_CLAIM = 'https://boxlite.ai/new_sign_in'

/** The token claims that identify one issued token, and whether a sign-in led to it. */
export interface IssuedToken {
  iat?: number
  exp?: number
  [NEW_SIGN_IN_CLAIM]?: unknown
}

/**
 * Records `user.login success` the first time the API accepts a newly issued
 * token for a user. Sign-in happens at the identity provider, so this first use
 * is the closest point the API sees. A renewal issues a new token and records
 * again, because log readers treat it as the person coming back. PostHog
 * receives only the sign-ins, which the token's claim tells apart.
 */
@Injectable()
export class LoginEventRecorder {
  private readonly logger = new Logger(LoginEventRecorder.name)

  constructor(@InjectRedis() private readonly redis: Redis) {}

  async recordFirstUse(userId: string, token: IssuedToken): Promise<void> {
    const secondsUntilExpiry = (token.exp ?? 0) - Math.floor(Date.now() / 1000)
    // Without both claims a token cannot be told apart from the next one.
    if (!token.iat || secondsUntilExpiry <= 0) {
      return
    }

    try {
      const firstUse = await this.redis.set(
        `business-event:user-login:${userId}:${token.iat}`,
        '1',
        'EX',
        secondsUntilExpiry,
        'NX',
      )
      if (firstUse !== 'OK') {
        return
      }
    } catch (error) {
      // A login event must never fail authentication.
      this.logger.warn(`Could not record login event for user ${userId}: ${error}`)
      return
    }

    const newSignIn = token[NEW_SIGN_IN_CLAIM]
    recordBusinessEvent({
      name: 'user.login',
      outcome: 'success',
      correlationId: userId,
      newSignIn: typeof newSignIn === 'boolean' ? newSignIn : undefined,
      ctx: Context.user({ userId, authMethod: 'jwt' }),
    })
  }
}
