/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Injectable, Logger, ServiceUnavailableException, UnauthorizedException } from '@nestjs/common'
import { PassportStrategy } from '@nestjs/passport'
import { createRemoteJWKSet, decodeJwt, jwtVerify } from 'jose'
import passport from 'passport'
import { Strategy } from 'passport-http-bearer'
import type { ApiKey } from '../api-key/api-key.entity'
import type { AuthContext } from '../common/interfaces/auth-context.interface'
import { TypedConfigService } from '../config/typed-config.service'
import { reportedBy } from '../exceptions/dependency-outage.exception'
import { OrganizationService } from '../organization/services/organization.service'
import { BOXLITE_ADMIN_USER_ID } from '../user/constants/admin-user.constant'
import { SystemRole } from '../user/enums/system-role.enum'

export const SERVICE_IDENTITY_STRATEGY = 'service-identity'

const GOOGLE_ISSUER = 'https://accounts.google.com'
const GOOGLE_KEYS = new URL('https://www.googleapis.com/oauth2/v3/certs')
const INVALID_TOKEN =
  /^ERR_(JWS_|JWT_|JWKS_NO_MATCHING_KEY|JWKS_MULTIPLE_MATCHING_KEYS|JOSE_ALG_NOT_ALLOWED|JOSE_NOT_SUPPORTED)/

// `CombinedAuthGuard` names this strategy, so an app that uses the guard without
// `AuthModule` needs it registered too. It admits nobody until the class below,
// which registers under the same name, replaces it.
passport.use(SERVICE_IDENTITY_STRATEGY, {
  name: SERVICE_IDENTITY_STRATEGY,
  authenticate(this: passport.StrategyCreated<passport.Strategy>) {
    this.fail()
  },
} as passport.Strategy)

/**
 * Admits Google service accounts listed in `ADMIN_SERVICE_ACCOUNTS` with the
 * rights of the shared admin key.
 *
 * It claims a token by issuer and audience together and decides claimed tokens
 * alone. Any other token, including a customer's own Google sign-in, belongs to
 * the strategies after it.
 */
@Injectable()
export class ServiceIdentityStrategy extends PassportStrategy(Strategy, SERVICE_IDENTITY_STRATEGY) {
  private readonly logger = new Logger(ServiceIdentityStrategy.name)
  private readonly googleKeys = createRemoteJWKSet(GOOGLE_KEYS)
  private readonly serviceAccounts: string[]
  private readonly audience: string

  constructor(
    configService: TypedConfigService,
    private readonly organizationService: OrganizationService,
  ) {
    super()
    this.serviceAccounts = configService.get('admin.serviceAccounts')
    this.audience = configService.get('dashboardBaseApiUrl')
  }

  /** Returning null lets the next strategy try; throwing ends authentication. */
  async validate(token: string): Promise<AuthContext | null> {
    if (!this.serviceAccounts.length || !this.claims(token)) return null
    const { email, email_verified } = await this.verify(token)
    if (email_verified !== true || typeof email !== 'string' || !this.serviceAccounts.includes(email)) {
      this.logger.warn(`Refused a Google identity that is not a listed service account: ${email}`)
      throw new UnauthorizedException()
    }
    return this.adminCaller(email)
  }

  private claims(token: string): boolean {
    try {
      const { iss, aud } = decodeJwt(token)
      return iss === GOOGLE_ISSUER && aud === this.audience
    } catch {
      return false
    }
  }

  private async verify(token: string) {
    try {
      const { payload } = await jwtVerify(token, this.googleKeys, {
        issuer: GOOGLE_ISSUER,
        audience: this.audience,
        algorithms: ['RS256'],
        requiredClaims: ['exp'],
      })
      return payload
    } catch (error) {
      if (INVALID_TOKEN.test(reportedBy(error).code)) throw new UnauthorizedException()
      throw new ServiceUnavailableException(
        { message: 'The identity provider is unavailable.', code: 'upstream_unavailable' },
        { cause: error },
      )
    }
  }

  /**
   * Guards hold an admin to its own organization and to granted permissions only
   * when the caller carries an API key, so the identity carries one that exists
   * in memory alone: the shared key's organization, and no permissions.
   */
  private async adminCaller(serviceAccount: string): Promise<AuthContext> {
    const { id: organizationId } = await this.organizationService.findDefaultForUser(BOXLITE_ADMIN_USER_ID)
    return {
      userId: BOXLITE_ADMIN_USER_ID,
      role: SystemRole.ADMIN,
      email: serviceAccount,
      organizationId,
      apiKey: { organizationId, userId: BOXLITE_ADMIN_USER_ID, name: serviceAccount, permissions: [] } as ApiKey,
    }
  }
}
