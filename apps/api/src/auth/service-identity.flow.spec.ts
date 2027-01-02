/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { createSign, generateKeyPairSync, type KeyObject } from 'node:crypto'
import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { Controller, Get, type INestApplication, UnauthorizedException, UseGuards } from '@nestjs/common'
import { PassportModule } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { createRemoteJWKSet } from 'jose'
import { FakeRedis } from '../../test/fake-redis'
import { AdminOrganizationNestedVirtualizationController } from '../admin/controllers/organization-nested-virtualization.controller'
import { AgentKeysController } from '../agent-accounts/agent-keys.controller'
import { AgentKeysService } from '../agent-accounts/agent-keys.service'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import type { AuthContextType } from '../common/interfaces/auth-context.interface'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { SystemRole } from '../user/enums/system-role.enum'
import { ApiKeyStrategy } from './api-key.strategy'
import { CombinedAuthGuard } from './combined-auth.guard'
import { JwtStrategy } from './jwt.strategy'
import { ServiceIdentityStrategy } from './service-identity.strategy'

jest.mock('jose', () => {
  const jose = jest.requireActual('jose')
  return { ...jose, createRemoteJWKSet: jest.fn(jose.createRemoteJWKSet) }
})

const GOOGLE_KEYS = 'https://www.googleapis.com/oauth2/v3/certs'
const GOOGLE_ISSUER = 'https://accounts.google.com'
const API = 'https://api.example.test'
const BACKOFFICE = 'backoffice@example-project.iam.gserviceaccount.com'
const ADMIN_KEY = 'shared-admin-key'
const ADMIN_ORGANIZATION = '00000000-0000-4000-8000-00000000000a'
const CUSTOMER_ORGANIZATION = '00000000-0000-4000-8000-00000000000c'

@Controller('whoami')
class WhoAmIController {
  @Get()
  @UseGuards(CombinedAuthGuard)
  get(@AuthContext() caller: AuthContextType) {
    return caller
  }
}

/** A signing-key endpoint whose reply a test can break. Like Google, it publishes the next key beside the current one. */
class KeyServer {
  readonly signing = generateKeyPairSync('rsa', { modulusLength: 2048 })
  private readonly next = generateKeyPairSync('rsa', { modulusLength: 2048 })
  broken = false
  requests = 0
  private server: Server

  async start() {
    this.server = createServer((_request, response) => {
      this.requests += 1
      response.statusCode = this.broken ? 500 : 200
      response.setHeader('content-type', 'application/json')
      const published = { current: this.signing, next: this.next }
      const keys = Object.entries(published).map(([kid, { publicKey }]) => ({
        ...publicKey.export({ format: 'jwk' }),
        kid,
        alg: 'RS256',
        use: 'sig',
      }))
      response.end(JSON.stringify({ keys }))
    })
    await new Promise<void>((resolve) => this.server.listen(0, '127.0.0.1', resolve))
  }

  get url() {
    return `http://127.0.0.1:${(this.server.address() as AddressInfo).port}/keys`
  }

  stop() {
    return new Promise((resolve) => this.server.close(resolve))
  }
}

function token(claims: Record<string, unknown>, signer: KeyObject, header: Record<string, unknown> = {}): string {
  const encode = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url')
  const unsigned = [
    encode({ alg: 'RS256', kid: 'current', ...header }),
    encode({ exp: Math.floor(Date.now() / 1000) + 600, ...claims }),
  ].join('.')
  return `${unsigned}.${createSign('RSA-SHA256').update(unsigned).sign(signer).toString('base64url')}`
}

// The real guards and login strategies run over HTTP. Google, the customer
// identity provider and storage are fixtures.
describe('service identities on admin routes', () => {
  const google = new KeyServer()
  const customers = new KeyServer()
  const apps: INestApplication[] = []

  beforeAll(() => Promise.all([google.start(), customers.start()]))
  afterAll(() => Promise.all([google.stop(), customers.stop()]))
  beforeEach(() => {
    google.broken = false
    google.requests = 0
    const { createRemoteJWKSet: fromUrl } = jest.requireActual('jose')
    jest
      .mocked(createRemoteJWKSet)
      .mockImplementation((url, options) => fromUrl(url.href === GOOGLE_KEYS ? new URL(google.url) : url, options))
  })
  afterEach(() => Promise.all(apps.splice(0).map((app) => app.close())))

  const identity = (claims: Record<string, unknown> = {}, signer = google.signing.privateKey, header = {}) =>
    token(
      { iss: GOOGLE_ISSUER, aud: API, sub: '1', email: BACKOFFICE, email_verified: true, ...claims },
      signer,
      header,
    )

  async function start(serviceAccounts: string[], customerIssuer = 'https://login.example.test') {
    const settings: Record<string, unknown> = {
      'admin.serviceAccounts': serviceAccounts,
      dashboardBaseApiUrl: API,
      'apiKey.validationCacheTtlSeconds': 30,
      'apiKey.userCacheTtlSeconds': 30,
    }
    const config = { get: (name: string) => settings[name] }
    const redis = new FakeRedis(new Map())
    const users = {
      findOne: async (id: string) => ({
        id,
        role: id === 'boxlite-admin' ? SystemRole.ADMIN : SystemRole.USER,
        name: id,
        email: `${id}@example.test`,
        emailVerified: true,
      }),
    }
    const keyOwners: Record<string, { organizationId: string; userId: string }> = {
      [ADMIN_KEY]: { organizationId: ADMIN_ORGANIZATION, userId: 'boxlite-admin' },
      'customer-key': { organizationId: CUSTOMER_ORGANIZATION, userId: 'customer' },
    }
    const apiKeys = {
      getApiKeyByValue: async (value: string) => {
        if (!keyOwners[value]) throw new UnauthorizedException()
        return { ...keyOwners[value], name: value, permissions: [] }
      },
      updateLastUsedAt: async () => undefined,
    }
    const module = await Test.createTestingModule({
      imports: [PassportModule.register({ session: false })],
      controllers: [WhoAmIController, AdminOrganizationNestedVirtualizationController, AgentKeysController],
      providers: [
        ServiceIdentityStrategy,
        { provide: TypedConfigService, useValue: config },
        { provide: getRedisConnectionToken(), useValue: redis },
        {
          provide: OrganizationService,
          useValue: {
            findOne: async (id: string) => ({ id, nestedVirtualizationEnabled: true }),
            findDefaultForUser: async (userId: string) => {
              if (userId !== 'boxlite-admin') throw new Error(`unexpected user ${userId}`)
              return { id: ADMIN_ORGANIZATION }
            },
          },
        },
        { provide: OrganizationUserService, useValue: { findOne: async () => null, findOneCached: async () => null } },
        { provide: AgentKeysService, useValue: { create: async () => ({ id: 'created' }) } },
        {
          provide: ApiKeyStrategy,
          useFactory: () =>
            new ApiKeyStrategy(
              redis as never,
              apiKeys as never,
              users as never,
              config as never,
              { findByApiKey: async (value: string) => (value === 'runner-key' ? { id: 'runner-1' } : null) } as never,
              { findOneByProxyApiKey: async () => null } as never,
            ),
        },
        {
          provide: JwtStrategy,
          useFactory: () =>
            new JwtStrategy(
              { issuer: customerIssuer, audience: 'customer-app', jwksUri: customers.url },
              users as never,
              config as never,
              { recordFirstUse: async () => undefined } as never,
            ),
        },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    const app = module.createNestApplication({ logger: false })
    apps.push(app)
    await app.listen(0, '127.0.0.1')
    const base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}`
    return (path: string, credential: string, method = 'GET') =>
      fetch(`${base}/${path}`, { method, headers: { authorization: `Bearer ${credential}` } })
  }

  const adminRoute = `admin/organizations/${CUSTOMER_ORGANIZATION}/nested-virtualization`

  it('admits a listed service account to an admin route', async () => {
    const request = await start([BACKOFFICE])
    const response = await request(adminRoute, identity())
    expect(response.status).toBe(200)
    expect(await response.json()).toEqual({ enabled: true })
  })

  it.each([
    ['an unlisted service account', { email: 'other@example-project.iam.gserviceaccount.com' }],
    ['an unverified email', { email_verified: false }],
    ['a missing email', { email: undefined }],
    ['another stage', { aud: 'https://api.other.test' }],
    ['another issuer', { iss: 'https://issuer.example.test' }],
    ['an expired identity', { exp: Math.floor(Date.now() / 1000) - 60 }],
    ['an identity without an expiry', { exp: undefined }],
  ])('refuses %s', async (_case, claims) => {
    const request = await start([BACKOFFICE])
    expect((await request(adminRoute, identity(claims))).status).toBe(401)
  })

  it('refuses a signature that is not from Google', async () => {
    const request = await start([BACKOFFICE])
    const stranger = generateKeyPairSync('rsa', { modulusLength: 2048 }).privateKey
    expect((await request(adminRoute, identity({}, stranger))).status).toBe(401)
    expect((await request(adminRoute, identity({}, stranger, { kid: 'unknown' }))).status).toBe(401)
    expect((await request(adminRoute, identity({}, stranger, { kid: undefined }))).status).toBe(401)
    expect((await request(adminRoute, identity({}, undefined, { alg: 'none' }))).status).toBe(401)
    expect((await request(adminRoute, identity({}, undefined, { alg: 'HS256' }))).status).toBe(401)
  })

  it('gives an identity the same caller as the shared key, under its own email', async () => {
    const request = await start([BACKOFFICE])
    const withKey = await (await request('whoami', ADMIN_KEY)).json()
    const withIdentity = await (await request('whoami', identity())).json()
    expect(withKey).toMatchObject({ userId: 'boxlite-admin', role: 'admin', organizationId: ADMIN_ORGANIZATION })
    expect(withIdentity).toEqual({
      ...withKey,
      email: BACKOFFICE,
      apiKey: { ...withKey.apiKey, name: BACKOFFICE },
    })
  })

  it('keeps an identity out of customer organizations that refuse the shared key', async () => {
    const request = await start([BACKOFFICE])
    const path = `v1/${CUSTOMER_ORGANIZATION}/agent-keys`
    expect((await request(path, ADMIN_KEY, 'POST')).status).toBe(403)
    expect((await request(path, identity(), 'POST')).status).toBe(403)
  })

  it('answers 503 to identities only while the Google signing keys are unreadable', async () => {
    google.broken = true
    const request = await start([BACKOFFICE])
    const signIn = token(
      { iss: 'https://login.example.test', aud: 'customer-app', sub: 'customer' },
      customers.signing.privateKey,
    )
    const refused = await request('whoami', identity())
    expect(refused.status).toBe(503)
    expect(await refused.json()).toMatchObject({ code: 'upstream_unavailable' })
    for (const credential of ['customer-key', 'runner-key', signIn])
      expect((await request('whoami', credential)).status).toBe(200)
  })

  it('ignores Google identities on a stage that lists no service account', async () => {
    const request = await start([])
    expect((await request(adminRoute, identity())).status).toBe(401)
    expect((await request(adminRoute, ADMIN_KEY)).status).toBe(200)
    expect(google.requests).toBe(0)
  })

  it.each([[[]], [[BACKOFFICE]]])('keeps customer sign-in through Google with the list %j', async (list) => {
    const request = await start(list, GOOGLE_ISSUER)
    const signIn = token({ iss: GOOGLE_ISSUER, aud: 'customer-app', sub: 'customer' }, customers.signing.privateKey)
    const response = await request('whoami', signIn)
    expect(response.status).toBe(200)
    expect(await response.json()).toMatchObject({ userId: 'customer', role: 'user' })
  })
})
