/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

/**
 * The login-time account link end to end: the real Post-Login Action, its
 * placeholders filled as the bootstrap configurator fills them, calling the
 * real preparation, result and status endpoints.
 *
 * Auth0 is played by `tenant()`, answering the calls the Action makes the way
 * the Auth0 docs describe them: the token endpoint for the link client's
 * Management API token and for the password-realm grant, `users-by-email`,
 * and the link. What only this test can catch is a break in the contract
 * between the Action and the API: a claim one side writes and the other does
 * not read, a key or audience the two disagree on. The cases follow the
 * design's table of every login against the accounts holding its address.
 */

import { NotFoundException, UnauthorizedException } from '@nestjs/common'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { runInNewContext } from 'node:vm'
import { TypedConfigService } from '../config/typed-config.service'
import { LinkedIdentityService } from '../user/linked-identity.service'
import { UserService } from '../user/user.service'
import { AccountLinkController } from './account-link.controller'
import { AccountLinkService } from './account-link.service'
import { AccountLinkConsentJobs, AccountLinkRegistrationProof } from './account-link-consent-jobs.service'

const SECRET = 'a-shared-secret-of-at-least-32-chars'
const API = 'https://api.dev.example.com'
const DOMAIN = 'example-tenant.us.auth0.com'
const PASSWORD_USER = 'auth0|primary'
const GOOGLE_USER = 'google-oauth2|103'
const GITHUB_USER = 'github|55'
const PASSWORD = 'correct horse'

type Handler = (event: any, api: any) => Promise<void>
type Call = { url: string; method: string; headers: Record<string, string>; body: any }
type Account = {
  user_id: string
  email_verified: boolean
  identities: Array<Record<string, string>>
  multifactor?: string[]
}

function identity(userId: string) {
  const [provider, id] = userId.split('|')
  return { provider, user_id: id, connection: provider === 'auth0' ? 'boxlite-users' : provider }
}

/**
 * An Auth0 user holding the address; `linked` names the sign-ins already linked to it, and `mfa`
 * enrols it in a factor, which Auth0 lists in the user's `multifactor`.
 */
function account(userId: string, { verified = true, linked = [] as string[], mfa = false } = {}): Account {
  return {
    user_id: userId,
    email_verified: verified,
    identities: [userId, ...linked].map(identity),
    ...(mfa ? { multifactor: ['guardian'] } : {}),
  }
}

function idToken(claims: Record<string, unknown>) {
  const encode = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url')
  return `${encode({ alg: 'RS256' })}.${encode(claims)}.signature`
}

function tenant(
  options: {
    // The users `users-by-email` answers with; a password account by default.
    accounts?: Account[]
    // The users BoxLite already has.
    known?: string[]
    lookup?: number
    grantError?: string
    idTokenSub?: string
    // Claims that replace the ID token's own, which are valid for this tenant.
    grant?: Record<string, unknown>
    adopt?: jest.Mock
    linkStatus?: number
    preparationPending?: boolean
    resumedOperationId?: string
    proof?: AccountLinkRegistrationProof
    independent?: string[]
    slowWrite?: boolean
    slowResult?: boolean
    preparationSignals?: Array<AbortSignal | undefined>
  } = {},
) {
  const calls: Call[] = []
  const accounts = options.accounts ?? [account(PASSWORD_USER)]
  const adopt = options.adopt ?? jest.fn().mockResolvedValue(undefined)
  const complete = jest.fn()
  const consentJobs: Pick<AccountLinkConsentJobs, 'prepare' | 'complete' | 'registrationProof'> = {
    prepare: async ({ id, source_id, target_id }) => {
      await adopt(target_id, source_id)
      return {
        operationId: options.resumedOperationId ?? id,
        ready: !options.preparationPending,
        dispatchUntil: Date.now() + 30000,
      }
    },
    complete,
    registrationProof: async (subject) =>
      options.proof ??
      (options.independent?.includes(subject)
        ? { state: 'standalone', generation: 'independent' }
        : { state: 'ordinary' }),
  }
  const known = new Set(options.known ?? [])
  const config = {
    get: jest.fn(() => true),
    getOrThrow: jest.fn(() => SECRET),
  } as unknown as TypedConfigService
  const users = { findOne: jest.fn(async (id: string) => (known.has(id) ? { id } : null)) }
  const controller = new AccountLinkController(
    config,
    new AccountLinkService(
      config,
      { adopt } as unknown as LinkedIdentityService,
      users as unknown as UserService,
      { createLog: jest.fn().mockResolvedValue({ id: 'audit' }), updateLog: jest.fn().mockResolvedValue({}) } as any,
      consentJobs as AccountLinkConsentJobs,
    ),
  )
  const passwordAccount = accounts.find((user) => user.identities.some((each) => each.connection === 'boxlite-users'))
  const grant = {
    iss: `https://${DOMAIN}/`,
    aud: 'link_456',
    exp: Math.floor(Date.now() / 1000) + 600,
    sub: options.idTokenSub ?? passwordAccount?.user_id,
    ...options.grant,
  }

  async function endpoint(answer: () => Promise<unknown>, status: number) {
    try {
      return { status, body: await answer() }
    } catch (error) {
      if (error instanceof UnauthorizedException) return { status: 401 }
      if (error instanceof NotFoundException) return { status: 404 }
      return { status: 500 }
    }
  }

  async function answer(call: Call): Promise<{ status: number; body?: unknown }> {
    if (call.url === `${API}/api/auth/link/registration-proof` && call.method === 'GET') {
      return endpoint(() => controller.registrationProof(call.headers.authorization), 200)
    }
    if (call.url === `${API}/api/auth/link/prepare` && call.method === 'POST') {
      return endpoint(() => controller.prepare(call.headers.authorization), 201)
    }
    if (call.url === `${API}/api/auth/link/result` && call.method === 'POST') {
      return endpoint(() => controller.result(call.headers.authorization), 204)
    }
    if (call.url === `${API}/api/auth/link/status` && call.method === 'GET') {
      return endpoint(() => controller.status(call.headers.authorization), 200)
    }
    if (call.url === `https://${DOMAIN}/oauth/token` && call.body.grant_type === 'client_credentials') {
      return { status: 200, body: { access_token: 'management-token', expires_in: 86400 } }
    }
    if (call.url === `https://${DOMAIN}/oauth/token`) {
      if (options.grantError) return { status: 403, body: { error: options.grantError, error_description: 'refused' } }
      return call.body.password === PASSWORD
        ? { status: 200, body: { id_token: idToken(grant) } }
        : { status: 403, body: { error: 'invalid_grant', error_description: 'Wrong email or password.' } }
    }
    if (call.url.startsWith(`https://${DOMAIN}/api/v2/users-by-email`)) {
      if (options.lookup) return { status: options.lookup, body: { error: 'too_many_requests' } }
      return { status: 200, body: accounts }
    }
    if (call.url.startsWith(`https://${DOMAIN}/api/v2/users/`) && call.url.endsWith('/identities')) {
      return { status: options.linkStatus ?? 201, body: [] }
    }
    return { status: 404 }
  }

  const timeout = jest.fn((_ms: number) => AbortSignal.abort())
  async function fetch(
    url: string,
    init: { method?: string; headers?: Record<string, string>; body?: string; signal?: AbortSignal } = {},
  ) {
    const call = {
      url,
      method: init.method ?? 'GET',
      headers: init.headers ?? {},
      body: init.body && JSON.parse(init.body),
    }
    if (!url.endsWith('/registration-proof')) calls.push(call)
    if (options.preparationSignals && url.endsWith('/prepare')) {
      options.preparationSignals.push(init.signal)
      throw new Error('simulated transport stall')
    }
    if (options.slowWrite && url.endsWith('/identities')) init.signal?.throwIfAborted()
    if (options.slowResult && url.endsWith('/result')) init.signal?.throwIfAborted()
    const { status, body } = await answer(call)
    return {
      ok: status >= 200 && status < 300,
      status,
      json: async () => body ?? {},
      text: async () => (body === undefined ? '' : JSON.stringify(body)),
    }
  }

  const filename = join(__dirname, '../../../infra/bootstrap/auth0/login-policy.js')
  const exports: Record<string, Handler> = {}
  // Inject the template values as globals so the coverage offsets match the on-disk Action.
  runInNewContext(
    readFileSync(filename, 'utf8'),
    {
      __BOXLITE_CLIENT_ID_JSON__: 'spa_123',
      __BOXLITE_DB_CONNECTION_JSON__: 'boxlite-users',
      __EMAIL_VERIFICATION_FORM_ID_JSON__: 'ap_verify',
      __ACCOUNT_LINK_API_ORIGIN_JSON__: API,
      __ACCOUNT_LINK_FORM_ID_JSON__: 'ap_link',
      __AUTH0_DOMAIN_JSON__: DOMAIN,
      __MCP_RESOURCE_URL_JSON__: '',
      __API_AUDIENCE_JSON__: '',
      exports,
      require,
      Buffer,
      URL,
      fetch,
      AbortSignal: options.slowResult || options.slowWrite ? { timeout } : AbortSignal,
      console: { log: () => undefined },
    },
    { filename },
  )
  return { action: exports, calls, adopt, complete, timeout }
}

function transaction() {
  const cache = new Map<string, string>()
  const seen = {
    renders: [] as Array<{ id: string; vars?: any }>,
    denied: [] as string[],
    primary: [] as string[],
    redirects: [] as string[],
  }
  const api = {
    access: { deny: (reason: string) => seen.denied.push(reason) },
    accessToken: { setCustomClaim: jest.fn() },
    authentication: { setPrimaryUser: (id: string) => seen.primary.push(id) },
    cache: {
      get: (key: string) => cache.has(key) && { value: cache.get(key) },
      set: (key: string, value: string) => cache.set(key, value),
    },
    redirect: { sendUserTo: (url: string) => seen.redirects.push(url) },
    prompt: { render: (id: string, options?: { vars?: any }) => seen.renders.push({ id, vars: options?.vars }) },
  }
  return { api, seen }
}

/** An unlinked browser login through `userId`'s sign-in, a moment ago. */
function login(userId: string, { user, ...overrides }: Record<string, any> = {}) {
  const { provider } = identity(userId)
  return {
    authorization: {},
    client: { client_id: 'spa_123' },
    connection:
      provider === 'auth0' ? { name: 'boxlite-users', strategy: 'auth0' } : { name: provider, strategy: provider },
    request: { ip: '203.0.113.7', hostname: 'auth.example.com' },
    secrets: {
      ACCOUNT_LINK_SECRET: SECRET,
      ACCOUNT_LINK_CLIENT_ID: 'link_456',
      ACCOUNT_LINK_CLIENT_SECRET: 'link-secret',
    },
    authentication: {
      methods: [{ name: provider === 'auth0' ? 'pwd' : 'federated', timestamp: new Date().toISOString() }],
    },
    stats: { logins_count: 4 },
    transaction: { protocol: 'oidc-basic-profile', redirect_uri: 'https://app.example.com/callback' },
    user: {
      user_id: userId,
      email: 'Ada@example.com',
      email_verified: true,
      name: 'Ada',
      identities: [identity(userId)],
      ...user,
    },
    ...overrides,
  }
}

const google = (overrides: Record<string, any> = {}) => login(GOOGLE_USER, overrides)
// Google signing in an address on Gmail, whose mail Google itself serves.
const gmail = ({ user, ...overrides }: Record<string, any> = {}) =>
  login(GOOGLE_USER, { ...overrides, user: { email: 'ada@gmail.com', ...user } })

/** Every link the Action asked the Management API for: what went into which user. */
function links(calls: Call[]) {
  return calls
    .filter((call) => call.url.endsWith('/identities'))
    .map((call) => ({
      into: decodeURIComponent(call.url.split('/users/')[1].replace('/identities', '')),
      ...call.body,
    }))
}

/** Sends the code page back, then the email Form's code; returns the last step. */
async function enterCode(action: Record<string, Handler>, event: Record<string, any>) {
  const page = transaction()
  await action.onContinuePostLogin({ ...event, prompt: { id: 'ap_link', fields: {} } }, page.api)
  expect(page.seen.renders.map((render) => render.id)).toEqual(['ap_verify'])
  const code = transaction()
  await action.onContinuePostLogin({ ...event, prompt: { id: 'ap_verify', fields: {} } }, code.api)
  return code
}

describe('login-time account link, Action and API together', () => {
  it('keeps a former source independent when either side signs in', async () => {
    const { action, calls, adopt } = tenant({
      accounts: [account(GOOGLE_USER), account(PASSWORD_USER)],
      independent: [GOOGLE_USER],
    })
    await action.onExecutePostLogin(gmail(), transaction().api)
    const password = transaction()
    await action.onExecutePostLogin(login(PASSWORD_USER, { stats: { logins_count: 1 } }), password.api)
    expect(password.seen.renders).toEqual([])
    expect(links(calls)).toEqual([])
    expect(adopt).not.toHaveBeenCalled()
  })

  it.each(['oidc-basic-profile', 'oauth2-device-code'])(
    'keeps a proven standalone identity on %s',
    async (protocol) => {
      const generation = 'a227821b-70b4-4761-8b54-52981b71b2c3'
      const { action, calls, adopt } = tenant({ proof: { state: 'standalone', generation } })
      const step = transaction()
      await action.onExecutePostLogin(gmail({ transaction: { protocol } }), step.api)
      expect(step.api.accessToken.setCustomClaim).toHaveBeenCalledWith('https://boxlite.ai/registration_generation', {
        subject: GOOGLE_USER,
        generation,
      })
      expect(links(calls)).toEqual([])
      expect(adopt).not.toHaveBeenCalled()
    },
  )

  it('does not mint signup proof during refresh', async () => {
    const { action } = tenant({ proof: { state: 'standalone', generation: 'unused' } })
    const step = transaction()
    await action.onExecutePostLogin(gmail({ transaction: { protocol: 'oauth2-refresh-token' } }), step.api)
    expect(step.api.accessToken.setCustomClaim).not.toHaveBeenCalledWith(
      'https://boxlite.ai/registration_generation',
      expect.anything(),
    )
  })

  describe('a Google login', () => {
    it('goes straight in when no other account holds the address', async () => {
      const { action, adopt, calls } = tenant({ accounts: [] })
      const step = transaction()

      await action.onExecutePostLogin(google(), step.api)

      expect(step.seen).toEqual({ renders: [], denied: [], primary: [], redirects: [] })
      expect(step.api.accessToken.setCustomClaim).toHaveBeenCalledWith('email_verified', true)
      expect(adopt).not.toHaveBeenCalled()
      expect(links(calls)).toEqual([])
    })

    it('folds into the password account holding the address once its password checks out', async () => {
      const { action, calls, adopt, complete } = tenant()
      const first = transaction()
      await action.onExecutePostLogin(google(), first.api)
      expect(first.seen.renders).toEqual([
        { id: 'ap_link', vars: expect.objectContaining({ title: 'Link your Google sign-in', mode: 'password' }) },
      ])

      const second = transaction()
      await action.onContinuePostLogin(
        google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }),
        second.api,
      )

      expect(second.seen.denied).toEqual([])
      expect(adopt.mock.calls).toEqual([[PASSWORD_USER, GOOGLE_USER]])
      expect(links(calls)).toEqual([{ into: PASSWORD_USER, provider: 'google-oauth2', user_id: '103' }])
      expect(second.seen.primary).toEqual([PASSWORD_USER])
      const grant = calls.find((call) => call.body?.grant_type?.endsWith('password-realm'))
      expect(grant).toMatchObject({
        headers: expect.objectContaining({ 'auth0-forwarded-for': '203.0.113.7' }),
        body: expect.objectContaining({ realm: 'boxlite-users', username: 'ada@example.com', client_id: 'link_456' }),
      })
      const order = calls.map((call) => call.url)
      expect(order.indexOf(`${API}/api/auth/link/prepare`)).toBeGreaterThan(-1)
      expect(order.findIndex((url) => url.endsWith('/identities'))).toBeGreaterThan(
        order.indexOf(`${API}/api/auth/link/prepare`),
      )
      expect(order.indexOf(`${API}/api/auth/link/result`)).toBeGreaterThan(
        order.findIndex((url) => url.endsWith('/identities')),
      )
      expect(complete).toHaveBeenCalledWith(
        { id: expect.any(String), source_id: GOOGLE_USER, target_id: PASSWORD_USER },
        'done',
        { attemptId: expect.any(String) },
      )
    })

    it('folds into the password account with no page when Google serves the address', async () => {
      const { action, calls, adopt } = tenant()
      const step = transaction()

      await action.onExecutePostLogin(gmail(), step.api)

      expect(step.seen).toEqual({ renders: [], denied: [], primary: [PASSWORD_USER], redirects: [] })
      expect(adopt.mock.calls).toEqual([[PASSWORD_USER, GOOGLE_USER]])
      expect(links(calls)).toEqual([{ into: PASSWORD_USER, provider: 'google-oauth2', user_id: '103' }])
      expect(calls.some((call) => call.body?.grant_type?.endsWith('password-realm'))).toBe(false)
    })

    it('goes on unlinked, on a Gmail address or not, when the password account has MFA', async () => {
      for (const login of [gmail, google]) {
        const { action, calls, adopt } = tenant({ accounts: [account(PASSWORD_USER, { mfa: true })] })
        const step = transaction()

        await action.onExecutePostLogin(login(), step.api)

        expect(step.seen).toEqual({ renders: [], denied: [], primary: [], redirects: [] })
        expect(adopt).not.toHaveBeenCalled()
        expect(links(calls)).toEqual([])
      }
    })

    it('folds into a GitHub account with no page when Google serves the address', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(GITHUB_USER)] })
      const step = transaction()

      await action.onExecutePostLogin(gmail(), step.api)

      expect(step.seen.renders).toEqual([])
      expect(adopt.mock.calls).toEqual([[GITHUB_USER, GOOGLE_USER]])
      expect(links(calls)).toEqual([{ into: GITHUB_USER, provider: 'google-oauth2', user_id: '103' }])
      expect(step.seen.primary).toEqual([GITHUB_USER])
    })

    it('keeps a Google user BoxLite knows and folds the GitHub account into it', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(GITHUB_USER)], known: [GOOGLE_USER, GITHUB_USER] })
      const step = transaction()

      await action.onExecutePostLogin(gmail(), step.api)

      expect(adopt.mock.calls).toEqual([[GOOGLE_USER, GITHUB_USER]])
      expect(links(calls)).toEqual([{ into: GOOGLE_USER, provider: 'github', user_id: '55' }])
      expect(step.seen.primary).toEqual([])
    })

    it('asks for a code first when Google does not serve the address', async () => {
      const { action, adopt } = tenant({ accounts: [account(GITHUB_USER)] })
      const step = transaction()

      await action.onExecutePostLogin(google(), step.api)

      expect(step.seen.renders).toEqual([
        { id: 'ap_link', vars: expect.objectContaining({ mode: 'code', lead: expect.stringMatching(/a code/) }) },
      ])
      expect(adopt).not.toHaveBeenCalled()
    })

    it('folds a GitHub account apart from the password account too when Google serves the address', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(PASSWORD_USER), account(GITHUB_USER)] })
      const step = transaction()

      await action.onExecutePostLogin(gmail(), step.api)

      expect(step.seen.renders).toEqual([])
      expect(adopt.mock.calls).toEqual([
        [PASSWORD_USER, GOOGLE_USER],
        [PASSWORD_USER, GITHUB_USER],
      ])
      expect(links(calls).map((each) => each.into)).toEqual([PASSWORD_USER, PASSWORD_USER])
      expect(step.seen.primary).toEqual([PASSWORD_USER])
    })

    it("leaves a GitHub account apart from the password account to GitHub's own next login otherwise", async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(PASSWORD_USER), account(GITHUB_USER)] })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(adopt.mock.calls).toEqual([[PASSWORD_USER, GOOGLE_USER]])
      expect(links(calls)).toEqual([{ into: PASSWORD_USER, provider: 'google-oauth2', user_id: '103' }])
    })
  })

  describe('a GitHub login', () => {
    it('reaches the Google account through the code the email Form mails', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(GOOGLE_USER)] })
      const event = login(GITHUB_USER)
      const page = transaction()
      await action.onExecutePostLogin(event, page.api)
      expect(page.seen.renders).toEqual([
        { id: 'ap_link', vars: expect.objectContaining({ title: 'Link your GitHub sign-in', mode: 'code' }) },
      ])

      const code = await enterCode(action, event)

      expect(adopt.mock.calls).toEqual([[GOOGLE_USER, GITHUB_USER]])
      expect(links(calls)).toEqual([{ into: GOOGLE_USER, provider: 'github', user_id: '55' }])
      expect(code.seen.primary).toEqual([GOOGLE_USER])
    })

    it('joins the account a password and Google already share, with its password', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(PASSWORD_USER, { linked: [GOOGLE_USER] })] })
      const step = transaction()

      await action.onContinuePostLogin(
        login(GITHUB_USER, { prompt: { id: 'ap_link', fields: { password: PASSWORD } } }),
        step.api,
      )

      expect(adopt.mock.calls).toEqual([[PASSWORD_USER, GITHUB_USER]])
      expect(links(calls)).toEqual([{ into: PASSWORD_USER, provider: 'github', user_id: '55' }])
      expect(step.seen.primary).toEqual([PASSWORD_USER])
    })
  })

  describe('a password login', () => {
    it("folds a password sign-up into the Google account on the strength of the sign-up's own code", async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(GOOGLE_USER)] })
      const step = transaction()

      await action.onExecutePostLogin(login(PASSWORD_USER, { stats: { logins_count: 1 } }), step.api)

      expect(step.seen.renders).toEqual([])
      expect(adopt.mock.calls).toEqual([[GOOGLE_USER, PASSWORD_USER]])
      expect(links(calls)).toEqual([{ into: GOOGLE_USER, provider: 'auth0', user_id: 'primary' }])
      expect(step.seen.primary).toEqual([GOOGLE_USER])
    })

    it('keeps a password account BoxLite knows once a code proves the address', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(GOOGLE_USER)], known: [PASSWORD_USER, GOOGLE_USER] })
      const event = login(PASSWORD_USER)
      const page = transaction()
      await action.onExecutePostLogin(event, page.api)
      expect(page.seen.renders).toEqual([
        {
          id: 'ap_link',
          vars: expect.objectContaining({ title: 'Link your email and password sign-in', mode: 'code' }),
        },
      ])

      const code = await enterCode(action, event)

      expect(adopt.mock.calls).toEqual([[PASSWORD_USER, GOOGLE_USER]])
      expect(links(calls)).toEqual([{ into: PASSWORD_USER, provider: 'google-oauth2', user_id: '103' }])
      expect(code.seen.primary).toEqual([])
    })

    it('folds a new password account and the Google and GitHub accounts apart into Google after the email Form', async () => {
      const { action, calls, adopt } = tenant({ accounts: [account(GITHUB_USER), account(GOOGLE_USER)] })
      const event = login(PASSWORD_USER, { user: { email_verified: false } })
      const first = transaction()
      await action.onExecutePostLogin(event, first.api)
      expect(first.seen.renders).toEqual([{ id: 'ap_verify', vars: undefined }])

      const second = transaction()
      await action.onContinuePostLogin({ ...event, prompt: { id: 'ap_verify', fields: {} } }, second.api)

      expect(adopt.mock.calls).toEqual([
        [GOOGLE_USER, PASSWORD_USER],
        [GOOGLE_USER, GITHUB_USER],
      ])
      expect(links(calls).map((each) => each.into)).toEqual([GOOGLE_USER, GOOGLE_USER])
      expect(second.seen.primary).toEqual([GOOGLE_USER])
    })

    it('joins an account that already shares two sign-ins instead of moving them', async () => {
      const shared = account(GOOGLE_USER, { linked: [GITHUB_USER] })
      const { action, calls, adopt } = tenant({ accounts: [shared], known: [PASSWORD_USER, GOOGLE_USER] })
      const event = login(PASSWORD_USER)
      await action.onExecutePostLogin(event, transaction().api)

      const code = await enterCode(action, event)

      expect(adopt.mock.calls).toEqual([[GOOGLE_USER, PASSWORD_USER]])
      expect(links(calls)).toEqual([{ into: GOOGLE_USER, provider: 'auth0', user_id: 'primary' }])
      expect(code.seen.primary).toEqual([GOOGLE_USER])
    })
  })

  describe('the proof', () => {
    it('asks again after a wrong password, and moves and links nothing', async () => {
      const { action, calls, adopt } = tenant()
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: 'wrong' } } }), step.api)

      expect(step.seen.renders).toEqual([
        {
          id: 'ap_link',
          vars: expect.objectContaining({ mode: 'password', error: expect.stringMatching(/not right/) }),
        },
      ])
      expect(adopt).not.toHaveBeenCalled()
      expect(links(calls)).toEqual([])
    })

    it('asks for the password when the page comes back without one', async () => {
      const { action, adopt } = tenant()
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: {} } }), step.api)

      expect(step.seen.renders).toEqual([
        { id: 'ap_link', vars: expect.objectContaining({ error: 'Enter the password.' }) },
      ])
      expect(adopt).not.toHaveBeenCalled()
    })

    it('sends a code page that comes back without Cancel to the email Form, not to the fold', async () => {
      const { action, adopt } = tenant({ accounts: [account(GOOGLE_USER)] })
      const step = transaction()

      await action.onContinuePostLogin(
        login(GITHUB_USER, { prompt: { id: 'ap_link', fields: { password: 'anything' } } }),
        step.api,
      )

      expect(step.seen.renders.map((render) => render.id)).toEqual(['ap_verify'])
      expect(adopt).not.toHaveBeenCalled()
    })

    it('proves an address the provider did not verify with the email Form first', async () => {
      const { action } = tenant()
      const unverified = google({ user: { email_verified: false } })
      const first = transaction()
      await action.onExecutePostLogin(unverified, first.api)
      expect(first.seen.renders).toEqual([{ id: 'ap_verify', vars: undefined }])

      const second = transaction()
      await action.onContinuePostLogin({ ...unverified, prompt: { id: 'ap_verify', fields: {} } }, second.api)
      expect(second.seen.renders).toEqual([{ id: 'ap_link', vars: expect.objectContaining({ mode: 'password' }) }])
    })

    it('ends the login when the password account demands MFA', async () => {
      const { action } = tenant({ grantError: 'mfa_required' })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(step.seen.denied).toEqual([expect.stringMatching(/multi-factor/)])
      expect(step.seen.primary).toEqual([])
    })

    it('refuses a password grant whose ID token names another account', async () => {
      const { action, adopt } = tenant({ idTokenSub: 'auth0|someone-else' })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(step.seen.denied).toEqual(['Account linking failed'])
      expect(adopt).not.toHaveBeenCalled()
    })

    it.each([
      ['another tenant as its issuer', { iss: 'https://another-tenant.us.auth0.com/' }],
      ['another client as its audience', { aud: 'another-client' }],
      ['an expiry in the past', { exp: Math.floor(Date.now() / 1000) - 60 }],
    ])('refuses a password grant whose ID token has %s', async (_case, grant) => {
      const { action, adopt } = tenant({ grant })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(step.seen.denied).toEqual(['Account linking failed'])
      expect(adopt).not.toHaveBeenCalled()
    })
  })

  describe('what is left alone', () => {
    it('leaves an account whose address was never verified out of the link', async () => {
      const { action, adopt } = tenant({ accounts: [account(PASSWORD_USER, { verified: false })] })
      const step = transaction()

      await action.onExecutePostLogin(google(), step.api)

      expect(step.seen.renders).toEqual([])
      expect(adopt).not.toHaveBeenCalled()
    })

    it('lets a user already linked to its account through without a lookup', async () => {
      const { action, calls } = tenant()
      const step = transaction()

      await action.onExecutePostLogin(
        google({ user: { identities: [identity(GOOGLE_USER), identity(GITHUB_USER)] } }),
        step.api,
      )

      expect(step.seen.renders).toEqual([])
      expect(calls).toEqual([])
    })

    it('leaves a login without an address its own identity', async () => {
      const { action, calls } = tenant()
      const step = transaction()

      await action.onExecutePostLogin(google({ user: { email: undefined } }), step.api)

      expect(step.seen.renders).toEqual([])
      expect(calls).toEqual([])
    })

    it('leaves a token refresh its identity without asking the Management API', async () => {
      const { action, calls } = tenant()
      const step = transaction()

      await action.onExecutePostLogin(google({ transaction: { protocol: 'oauth2-refresh-token' } }), step.api)

      expect(step.seen.denied).toEqual([])
      expect(step.seen.renders).toEqual([])
      expect(calls).toEqual([])
    })

    it('lets a login through unlinked when the Management API throttles the lookup', async () => {
      const { action } = tenant({ lookup: 429 })
      const step = transaction()

      await action.onExecutePostLogin(google(), step.api)

      expect(step.seen.denied).toEqual([])
      expect(step.seen.renders).toEqual([])
    })

    it('does not link when BoxLite cannot move the data', async () => {
      const { action, calls } = tenant({ adopt: jest.fn().mockRejectedValue(new Error('database down')) })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(step.seen.denied).toEqual([expect.stringMatching(/unavailable/)])
      expect(links(calls)).toEqual([])
    })

    it('reports a confirmed rejection and lets the user sign in again to retry', async () => {
      const { action, complete } = tenant({ linkStatus: 403 })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(complete).toHaveBeenCalledWith(expect.objectContaining({ source_id: GOOGLE_USER }), 'failed', {
        attemptId: expect.any(String),
      })
      expect(step.seen.denied).toEqual([expect.stringMatching(/sign in again to retry/i)])
    })

    it('tells the user to wait without asking Auth0 to repeat a pending link', async () => {
      const { action, calls, complete } = tenant({ preparationPending: true })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(links(calls)).toEqual([])
      expect(complete).not.toHaveBeenCalled()
      expect(step.seen.denied).toEqual([expect.stringMatching(/still checking/i)])
    })

    it('bounds both preparation attempts with abort signals', async () => {
      const preparationSignals: Array<AbortSignal | undefined> = []
      const { action, calls } = tenant({ preparationSignals })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(links(calls)).toEqual([])
      expect(preparationSignals).toEqual([expect.any(AbortSignal), expect.any(AbortSignal)])
    })

    it('keeps the operation pending when the Auth0 write exceeds the login budget', async () => {
      const { action, calls, complete } = tenant({ slowWrite: true })
      const step = transaction()
      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)
      expect(links(calls)).toHaveLength(1)
      expect(complete).not.toHaveBeenCalled()
      expect(step.seen.denied).toEqual([expect.stringMatching(/still checking/i)])
    })

    it('continues the login when a confirmed link exceeds the result callback deadline', async () => {
      const { action, complete, timeout } = tenant({ slowResult: true })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(timeout).toHaveBeenCalledWith(expect.any(Number))
      expect(timeout.mock.lastCall?.[0]).toBeLessThanOrEqual(2000)
      expect(complete).not.toHaveBeenCalled()
      expect(step.seen.denied).toEqual([])
      expect(step.seen.primary).toEqual([PASSWORD_USER])
    })

    it('binds a successful retry to the existing operation and the fresh attempt', async () => {
      const operationId = 'c0421f9e-3679-4d67-911d-d80b957212a0'
      const { action, calls, complete } = tenant({ resumedOperationId: operationId })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(links(calls)).toHaveLength(1)
      expect(complete).toHaveBeenCalledWith(expect.objectContaining({ id: operationId }), 'done', {
        attemptId: expect.any(String),
      })
      expect(complete.mock.calls[0][2].attemptId).not.toBe(operationId)
      expect(step.seen.primary).toEqual([PASSWORD_USER])
    })

    it('keeps an unclassified Auth0 failure eligible for a later confirmation', async () => {
      const { action, complete } = tenant({ linkStatus: 503 })
      const step = transaction()

      await action.onContinuePostLogin(google({ prompt: { id: 'ap_link', fields: { password: PASSWORD } } }), step.api)

      expect(complete).not.toHaveBeenCalled()
      expect(step.seen.denied).toEqual([expect.stringMatching(/still checking/i)])
    })
  })

  describe('Cancel and reopening', () => {
    it.each([
      [
        'a new user, who would get a second account, is logged out to the login page',
        [] as string[],
        ['https://auth.example.com/v2/logout?client_id=spa_123&returnTo=https%3A%2F%2Fapp.example.com'],
      ],
      ['a user BoxLite knows goes on unlinked', [GOOGLE_USER], [] as string[]],
    ])('on Cancel, even with a password typed, %s', async (_case, known, redirects) => {
      const { action, adopt, calls } = tenant({ known })
      const step = transaction()

      await action.onContinuePostLogin(
        google({ prompt: { id: 'ap_link', fields: { cancel: 'cancel', password: PASSWORD } } }),
        step.api,
      )

      expect(step.seen.redirects).toEqual(redirects)
      expect(step.seen.denied).toEqual([])
      expect(step.seen.renders).toEqual([])
      expect(adopt).not.toHaveBeenCalled()
      expect(links(calls)).toEqual([])
    })

    it('ends a login that would reopen the link page from an earlier sign-in, as the app opened again does', async () => {
      const { action } = tenant()
      const step = transaction()
      const earlier = new Date(Date.now() - 5 * 60 * 1000).toISOString()

      await action.onExecutePostLogin(
        google({ authentication: { methods: [{ name: 'federated', timestamp: earlier }] } }),
        step.api,
      )

      // A denial would keep the Auth0 session, and the app's next login would
      // come straight back to the link page.
      expect(step.seen.denied).toEqual([])
      expect(step.seen.renders).toEqual([])
      expect(step.seen.redirects).toEqual([
        'https://auth.example.com/v2/logout?client_id=spa_123&returnTo=https%3A%2F%2Fapp.example.com',
      ])
    })

    it('lets an earlier sign-in through when there is no page to show', async () => {
      const { action } = tenant({ accounts: [] })
      const step = transaction()
      const earlier = new Date(Date.now() - 5 * 60 * 1000).toISOString()

      await action.onExecutePostLogin(
        google({ authentication: { methods: [{ name: 'federated', timestamp: earlier }] } }),
        step.api,
      )

      expect(step.seen).toEqual({ renders: [], denied: [], primary: [], redirects: [] })
    })

    it('sends a CLI login to the logout page without a return address it cannot use', async () => {
      const { action } = tenant()
      const step = transaction()
      const earlier = new Date(Date.now() - 5 * 60 * 1000).toISOString()

      await action.onExecutePostLogin(
        google({
          authentication: { methods: [{ name: 'federated', timestamp: earlier }] },
          transaction: { protocol: 'oidc-basic-profile', redirect_uri: 'http://127.0.0.1:5555/callback' },
        }),
        step.api,
      )

      // Auth0 then returns to the client's first Allowed Logout URL.
      expect(step.seen.redirects).toEqual(['https://auth.example.com/v2/logout?client_id=spa_123'])
    })

    it('denies a login it cannot send to the logout page', async () => {
      const { action } = tenant()
      const step = transaction()
      const earlier = new Date(Date.now() - 5 * 60 * 1000).toISOString()

      await action.onExecutePostLogin(
        google({
          authentication: { methods: [{ name: 'federated', timestamp: earlier }] },
          transaction: { protocol: 'oidc-basic-profile' },
        }),
        step.api,
      )

      expect(step.seen.redirects).toEqual([])
      expect(step.seen.denied).toEqual([expect.stringMatching(/cancelled/)])
    })

    it('shows the page when Auth0 records no sign-in to date', async () => {
      const { action } = tenant()
      const step = transaction()

      await action.onExecutePostLogin(google({ authentication: { methods: [] } }), step.api)

      expect(step.seen.renders.map((render) => render.id)).toEqual(['ap_link'])
    })
  })

  describe('the link page', () => {
    it('renders every var the link Form reads', async () => {
      const { action } = tenant()
      const step = transaction()
      const form = readFileSync(join(__dirname, '../../../infra/bootstrap/auth0/account-link-form.json'), 'utf8')

      await action.onExecutePostLogin(google(), step.api)

      const read = [...form.matchAll(/\{\{vars\.(\w+)\}\}/g)].map((match) => match[1])
      expect(read).toEqual(expect.arrayContaining(['address', 'render', 'mode']))
      expect(Object.keys(step.seen.renders[0].vars)).toEqual(expect.arrayContaining(read))
    })

    it('names the provider and gives every render a fresh id', async () => {
      const { action } = tenant()
      const github = login(GITHUB_USER)
      const first = transaction()
      const again = transaction()

      await action.onExecutePostLogin(github, first.api)
      await action.onContinuePostLogin(
        { ...github, prompt: { id: 'ap_link', fields: { password: 'wrong' } } },
        again.api,
      )

      expect(first.seen.renders[0].vars.title).toBe('Link your GitHub sign-in')
      expect(again.seen.renders[0].vars.error).toMatch(/not right/)
      expect(again.seen.renders[0].vars.render).not.toBe(first.seen.renders[0].vars.render)
    })
  })
})
