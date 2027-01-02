// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { exportJWK, generateKeyPair, SignJWT } from 'jose'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { createServer, type IncomingHttpHeaders, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { DataSource } from 'typeorm'
import { PostgresQueryRunner } from 'typeorm/driver/postgres/PostgresQueryRunner'
import { SealingKeys } from '../common/utils/sealed'
import type { TypedConfigService } from '../config/typed-config.service'
import { AgentConsole1798000000000 } from '../migrations/pre-deploy/1798000000000-agent-console-migration'
import { AddAgentAccountsAndStarts1798210800000 } from '../migrations/pre-deploy/1798210800000-add-agent-accounts-and-starts-migration'
import { AddAgentAccountTypes1798416000000 } from '../migrations/pre-deploy/1798416000000-add-agent-account-types-migration'
import { OrganizationUserRemovedEvent } from '../organization/events/organization-user-removed.event'
import { AccountNotConnected, AccountUnavailable, AgentAccountsService, type Person } from './agent-accounts.service'
import { KEY_PROVIDERS, type KeyProviderId } from './key-providers'
import { OPENAI_API, OpenAiClient } from './openai.client'
import * as sending from './provider-request'
import type { ProviderRequest } from './provider-request'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `agent_accounts_${process.pid}_${randomUUID().replaceAll('-', '')}`
const REDIRECT = 'http://127.0.0.1:3001/api/agent-accounts/chatgpt/callback'

/** OpenAI's side: every code and refresh token works once, and `requests` records what it was sent. */
class FakeOpenAi {
  server!: Server
  url!: string
  private keys!: Awaited<ReturnType<typeof generateKeyPair>>
  requests: { path: string; form: URLSearchParams; bearer?: string; body: string }[] = []
  codes = new Map<string, { challenge: string; nonce: string; subject: string }>()
  live = new Set<string>()
  valid = new Set<string>()
  scope = 'openid chatgpt.tokens.use.direct'
  audience?: string
  withoutIdToken = false
  onRefresh: 'answer' | 'same session' | 'hang up' | 403 | 503 = 'answer'
  onRevoke = 200
  /** What `/models` answers to every credential, a renewed one too. */
  refusal?: 401 | 403
  hold?: Promise<void>
  beforeExchange?: () => Promise<void>
  /** One-time codes by device ID. `approved` holds who approved it. */
  devices = new Map<string, { user: string; approved?: string }>()
  onPoll?: number
  beforePollAnswer?: () => Promise<void>
  /** What a poll answers when another one got the approval meanwhile. */
  afterUse?: number

  async start() {
    this.keys = await generateKeyPair('RS256')
    const jwk = { ...(await exportJWK(this.keys.publicKey)), kid: 'k', alg: 'RS256' }
    this.server = createServer(async (req, res) => {
      const chunks: Buffer[] = []
      for await (const chunk of req) chunks.push(chunk as Buffer)
      const body = Buffer.concat(chunks).toString()
      const json = req.headers['content-type'] === 'application/json'
      const form = new URLSearchParams(json ? JSON.parse(body) : body)
      const path = String(req.url)
      const bearer = req.headers.authorization?.replace('Bearer ', '')
      this.requests.push({ path, form, bearer, body })
      const answer = (status: number, body: unknown) =>
        res.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(body))
      if (path.endsWith('/jwks.json')) return answer(200, { keys: [jwk] })
      if (path === '/api/accounts/deviceauth/usercode') {
        const id = `device-${randomBytes(4).toString('hex')}`
        this.devices.set(id, { user: `CODE-${randomBytes(2).toString('hex')}` })
        return answer(200, { device_auth_id: id, user_code: this.devices.get(id)?.user, interval: '5' })
      }
      if (path === '/api/accounts/deviceauth/token') {
        if (this.onPoll) return answer(this.onPoll, {})
        const { device_auth_id, user_code } = JSON.parse(body)
        const device = this.devices.get(device_auth_id)
        const subject = device?.user === user_code ? device?.approved : undefined
        await this.beforePollAnswer?.()
        if (this.afterUse && !this.devices.has(device_auth_id)) return answer(this.afterUse, {})
        if (!subject) return answer(403, {})
        const verifier = randomBytes(16).toString('hex')
        const code = randomBytes(8).toString('hex')
        this.codes.set(code, {
          challenge: createHash('sha256').update(verifier).digest('base64url'),
          nonce: '',
          subject,
        })
        return answer(200, { authorization_code: code, code_verifier: verifier })
      }
      // OpenAI answers 200 to a form here too, but does not look at the token.
      if (path === '/oauth/revoke' && json) this.live.delete(form.get('token') ?? '')
      if (path.endsWith('/revoke')) return answer(this.onRevoke, {})
      if (path === '/codex/models?client_version=0.177.4') {
        if (this.refusal) return answer(this.refusal, {})
        if (!this.valid.has(bearer ?? '') || req.headers['chatgpt-account-id'] !== 'acct-ana') return answer(401, {})
        return answer(200, { models: [{ slug: 'gpt-6.2-sol', visibility: 'list' }] })
      }
      if (path === '/models') {
        if (this.refusal) return answer(this.refusal, {})
        if (!this.valid.has(bearer ?? '')) return answer(401, { detail: 'no' })
        return answer(
          200,
          bearer?.startsWith('sk-')
            ? { data: [{ id: 'gpt-6' }] }
            : {
                models: [
                  { slug: 'gpt-6.2-sol', visibility: 'list' },
                  { slug: 'gpt-secret', visibility: 'hide' },
                ],
              },
        )
      }
      if (form.get('grant_type') === 'refresh_token') {
        await this.hold
        if (typeof this.onRefresh === 'number') return answer(this.onRefresh, {})
        if (this.onRefresh === 'same session') {
          const { refresh_token, ...rest } = await this.tokens(form.get('client_id') ?? '', '', 'ana@openai')
          this.live.delete(refresh_token)
          return answer(200, rest)
        }
        if (!this.live.delete(form.get('refresh_token') ?? '')) return answer(400, { error: 'refresh_token_reused' })
        if (this.onRefresh === 'hang up') return res.destroy()
        return answer(200, await this.tokens(form.get('client_id') ?? '', '', 'ana@openai'))
      }
      await this.beforeExchange?.()
      const code = this.codes.get(form.get('code') ?? '')
      this.codes.delete(form.get('code') ?? '')
      const challenge = createHash('sha256')
        .update(form.get('code_verifier') ?? '')
        .digest('base64url')
      if (code?.challenge !== challenge) return answer(400, { error: 'invalid_grant' })
      return answer(200, await this.tokens(form.get('client_id') ?? '', code.nonce, code.subject))
    })
    await new Promise<void>((done) => this.server.listen(0, '127.0.0.1', done))
    this.url = `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`
  }
  /** The person approves in the browser, and OpenAI sends back a code. */
  approve(signInUrl: string, subject = 'ana@openai') {
    const sent = Object.fromEntries(new URL(signInUrl).searchParams)
    const code = randomBytes(8).toString('hex')
    this.codes.set(code, { challenge: sent.code_challenge, nonce: sent.nonce, subject })
    return { code, state: sent.state, clientId: 'oaiapp_ana' }
  }
  private async tokens(clientId: string, nonce: string, subject: string) {
    const access = `access-${randomBytes(6).toString('hex')}`
    const refresh = `refresh-${randomBytes(6).toString('hex')}`
    this.valid.add(access)
    this.live.add(refresh)
    const idToken = await new SignJWT({ nonce, 'https://api.openai.com/auth': { chatgpt_account_id: 'acct-ana' } })
      .setProtectedHeader({ alg: 'RS256', kid: 'k' })
      .setSubject(subject)
      .setIssuer(this.url)
      .setAudience(this.audience ?? clientId)
      .setExpirationTime('1h')
      .sign(this.keys.privateKey)
    return {
      access_token: access,
      refresh_token: refresh,
      ...(!this.withoutIdToken && { id_token: idToken }),
      expires_in: 3600,
      scope: this.scope,
    }
  }
  sent = (path: string, field: string) =>
    this.requests.filter((r) => r.path.endsWith(path) && r.form.get(field)).map((r) => r.form.get(field))
}

describeIfDatabase('agent accounts (real PostgreSQL, an OpenAI on localhost)', () => {
  let db: DataSource
  let openai: FakeOpenAi
  let service: AgentAccountsService
  const org = randomUUID()
  const ana: Person = { organizationId: org, userId: 'ana' }
  const ben: Person = { organizationId: randomUUID(), userId: 'ben' }
  const key = randomBytes(32).toString('base64')

  /** One API instance. */
  const instance = (settings: Record<string, string | boolean | undefined> = {}) => {
    const values: Record<string, string | boolean | undefined> = {
      'agentAccounts.encryptionKeys': key,
      'agentAccounts.openaiRedirectUri': REDIRECT,
      'agentAccounts.openaiApiUrl': openai.url,
      ...settings,
    }
    const read = (name: string) => values[name]
    const made = new AgentAccountsService(
      db,
      { get: read, getOrThrow: read } as unknown as TypedConfigService,
      Object.assign(new OpenAiClient(), { auth: openai.url }),
    )
    // ChatGPT tokens only go to OpenAI's real address, which this test must not call.
    jest.spyOn(made as unknown as { api: () => string }, 'api').mockReturnValue(openai.url)
    jest.spyOn(made as unknown as { codexApi: () => string }, 'codexApi').mockReturnValue(openai.url + '/codex')
    return made
  }
  const signIn = async (who = ana) => service.completeSignIn(who, openai.approve(await service.startSignIn(who)))
  // By a margin, because the API compares it with its own clock, which may be behind the database's.
  const expireSoon = () => db.query(`UPDATE agent_account SET renew_at = now() - interval '1 minute'`)
  const chatgpt = async (who = ana) => (await service.list(who)).find((account) => account.provider === 'chatgpt')
  const refused = { status: 409 }
  const fail = (): never => {
    throw new Error('disk full')
  }

  beforeAll(async () => {
    openai = new FakeOpenAi()
    await openai.start()
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      extra: { options: `-c search_path=${schema}` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await db.query('INSERT INTO organization VALUES ($1), ($2)', [org, ben.organizationId])
    await db.query('CREATE TABLE box (id varchar PRIMARY KEY, state varchar)')
    await db.query('CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar)')
    const runner = db.createQueryRunner()
    await new AgentConsole1798000000000().up(runner)
    await new AddAgentAccountsAndStarts1798210800000().up(runner)
    await new AddAgentAccountTypes1798416000000().up(runner)
    await runner.release()
  })
  afterAll(async () => {
    openai?.server.closeAllConnections()
    openai?.server.close()
    if (!db?.isInitialized) return
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  })
  beforeEach(async () => {
    await db.query('TRUNCATE agent_account, agent_account_attempt, organization_user CASCADE')
    await db.query(`INSERT INTO organization_user VALUES ($1, 'ana'), ($2, 'ben')`, [org, ben.organizationId])
    Object.assign(openai, {
      requests: [],
      scope: 'openid chatgpt.tokens.use.direct',
      audience: undefined,
      withoutIdToken: false,
    })
    Object.assign(openai, {
      onRefresh: 'answer',
      onRevoke: 200,
      hold: undefined,
      onPoll: undefined,
      afterUse: undefined,
      beforePollAnswer: undefined,
      refusal: undefined,
      beforeExchange: undefined,
    })
    openai.live.clear()
    openai.valid.clear()
    service = instance()
  })

  describe('with a one-time code', () => {
    const codes = { 'agentAccounts.openaiDeviceSignIn': true, 'agentAccounts.openaiRedirectUri': undefined }
    /** The person enters the code at OpenAI. */
    const enter = (code: string, subject = 'ana@openai') => {
      for (const device of openai.devices.values()) if (device.user === code) device.approved = subject
    }
    /** The time of the next poll is sealed, so the clock moves instead. */
    const later = (seconds = 6) => {
      const now = Date.now() + seconds * 1000
      jest.spyOn(Date, 'now').mockReturnValue(now)
    }
    const polls = () => openai.requests.filter(({ path }) => path.endsWith('deviceauth/token')).length
    const exchanges = () => openai.sent('/token', 'code').length
    const connect = async (who = ana) => {
      enter((await service.startCode(who)).code)
      later()
      expect(await service.finishCode(who)).toBe(true)
    }
    beforeEach(() => {
      openai.devices.clear()
      service = instance(codes)
    })
    afterEach(() => jest.restoreAllMocks())

    it('connects the person who entered it, for Codex only, and shows or stores no readable token', async () => {
      const { url, code } = await service.startCode(ana)
      expect(url).toBe(openai.url + '/codex/device')
      later()
      expect(await service.finishCode(ana)).toBe(false)
      expect(await chatgpt()).toEqual({ provider: 'chatgpt', status: 'none', models: {} })
      enter(code)
      later()
      // Ben's page asks while Ana's code is approved.
      expect(await service.finishCode(ben)).toBe(false)
      expect(await service.finishCode(ana)).toBe(true)
      expect(await chatgpt(ben)).toMatchObject({ status: 'none' })
      expect(await chatgpt()).toEqual({
        provider: 'chatgpt',
        status: 'connected',
        connected_at: expect.any(String),
        models: { codex: ['gpt-6.2-sol'] },
      })
      const exchange = openai.requests.find(({ form }) => form.get('code'))
      expect(exchange?.path).toBe('/oauth/token')
      expect(Object.fromEntries(exchange?.form ?? [])).toMatchObject({
        client_id: 'app_EMoamEEZ73f0CkXaXp7hrann',
        redirect_uri: openai.url + '/deviceauth/callback',
      })
      expect(exchange?.form.has('resource')).toBe(false)
      expect(await service.credential(ana, 'chatgpt')).toMatchObject({
        api: openai.url + '/codex',
        chatgptAccount: 'acct-ana',
      })
      const shown = JSON.stringify([await service.list(ana), await db.query('SELECT * FROM agent_account')])
      for (const secret of [...openai.valid, ...openai.live, 'acct-ana']) expect(shown).not.toContain(secret)
    })

    it('asks OpenAI once per interval, and exchanges once, on two API instances', async () => {
      const other = instance(codes)
      const { code } = await service.startCode(ana)
      expect(await service.finishCode(ana)).toBe(false)
      expect(polls()).toBe(0)
      later()
      await Promise.all([service, other, service, other].map((api) => api.finishCode(ana)))
      expect(polls()).toBe(1)

      // Both polls overlap, and both see the approval.
      enter(code)
      let release = () => undefined as void
      openai.beforePollAnswer = () => new Promise((done) => (release = ((prior) => () => (prior(), done()))(release)))
      later()
      const first = service.finishCode(ana)
      while (polls() < 2) await new Promise((next) => setTimeout(next, 5))
      later()
      const second = other.finishCode(ana)
      while (polls() < 3) await new Promise((next) => setTimeout(next, 5))
      await new Promise((next) => setTimeout(next, 50))
      release()
      expect((await Promise.all([first, second])).sort()).toEqual([false, true])
      expect(exchanges()).toBe(1)
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
      expect((await chatgpt())?.sign_in_error).toBeUndefined()
    })

    it('keeps quiet when a late poll hears that the code was used already', async () => {
      const other = instance(codes)
      enter((await service.startCode(ana)).code)
      later()
      // The second instance connects the account while the first still waits for its answer.
      openai.beforePollAnswer = async () => {
        openai.beforePollAnswer = undefined
        later()
        expect(await other.finishCode(ana)).toBe(true)
        openai.devices.clear()
      }
      openai.afterUse = 400
      expect(await service.finishCode(ana)).toBe(false)
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
      expect((await chatgpt())?.sign_in_error).toBeUndefined()
    })

    it('drops the approval of a code that a newer one replaced meanwhile', async () => {
      enter((await service.startCode(ana)).code)
      later()
      openai.beforePollAnswer = async () => void (await service.startCode(ana))
      expect(await service.finishCode(ana)).toBe(false)
      expect(exchanges()).toBe(0)
      expect(await db.query('SELECT 1 FROM agent_account_attempt')).toHaveLength(1)
      expect(await chatgpt()).toEqual({ provider: 'chatgpt', status: 'none', models: {} })
    })

    it('does not connect again with a code approved before the account was removed', async () => {
      await connect()
      enter((await service.startCode(ana)).code)
      expect(await service.remove(ana, 'chatgpt')).toBe(true)
      later()
      expect(await service.finishCode(ana)).toBe(false)
      expect(await chatgpt()).toEqual({ provider: 'chatgpt', status: 'none', models: {} })
      expect(openai.live.size).toBe(0)
    })

    it('ends the new session when the account is removed while a code is exchanged', async () => {
      await connect()
      enter((await service.startCode(ana)).code)
      later()
      openai.beforeExchange = async () => void (await service.remove(ana, 'chatgpt'))
      expect(await service.finishCode(ana)).toBe(false)
      expect(exchanges()).toBe(2)
      expect(await chatgpt()).toEqual({ provider: 'chatgpt', status: 'none', models: {} })
      expect(openai.live.size).toBe(0)
    })

    it('ends the new session when the person gets a newer code while the last one is exchanged', async () => {
      enter((await service.startCode(ana)).code)
      later()
      openai.beforeExchange = async () => void (await service.startCode(ana))
      expect(await service.finishCode(ana)).toBe(false)
      expect(openai.live.size).toBe(0)
      expect(await chatgpt()).toEqual({ provider: 'chatgpt', status: 'none', models: {} })
      openai.beforeExchange = undefined
      await connect()
    })

    it('says why a code did not work, and then takes a new one', async () => {
      await service.startCode(ana)
      await db.query('UPDATE agent_account_attempt SET expires_at = now()')
      later()
      expect(await service.finishCode(ana)).toBe(false)
      expect(polls()).toBe(0)
      expect(await chatgpt()).toMatchObject({ status: 'none', sign_in_error: 'This code ran out. Get a new one.' })

      await service.startCode(ana)
      expect((await chatgpt())?.sign_in_error).toBeUndefined()
      openai.onPoll = 400
      later()
      expect(await service.finishCode(ana)).toBe(false)
      expect(await chatgpt()).toMatchObject({ sign_in_error: 'This sign-in did not work. Get a new code.' })
      openai.onPoll = undefined
      await connect()
      expect((await chatgpt())?.sign_in_error).toBeUndefined()
    })

    it.each([403, 404, 429, 503])('keeps waiting when OpenAI answers %s', async (status) => {
      enter((await service.startCode(ana)).code)
      openai.onPoll = status
      later()
      expect(await service.finishCode(ana)).toBe(false)
      openai.onPoll = undefined
      later()
      expect(await service.finishCode(ana)).toBe(true)
    })

    it('ends a session that cannot be kept', async () => {
      await connect()
      enter((await service.startCode(ana)).code, 'someone@openai')
      later()
      expect(await service.finishCode(ana)).toBe(false)
      expect((await chatgpt())?.sign_in_error).toContain('different ChatGPT account')
      const revoked = openai.requests.filter(({ path }) => path === '/oauth/revoke')
      expect(revoked).toHaveLength(1)
      // Only the session of the first sign-in is left.
      expect(openai.live.size).toBe(1)
      expect(openai.live).not.toContain(revoked[0].form.get('token'))
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
    })

    it('renews once on two instances, at the address and with the client of Codex', async () => {
      await connect()
      await expireSoon()
      const other = instance(codes)
      const used = await Promise.all([service, other, other].map((api) => api.credential(ana, 'chatgpt')))
      expect(new Set(used.map(({ token }) => token)).size).toBe(1)
      expect(used[0]).toMatchObject({ api: openai.url + '/codex', chatgptAccount: 'acct-ana' })
      const renewals = openai.requests.filter(({ form }) => form.get('refresh_token'))
      expect(renewals).toHaveLength(1)
      expect(renewals[0].path).toBe('/oauth/token')
      expect(JSON.parse(renewals[0].body)).toMatchObject({ grant_type: 'refresh_token' })
      expect(renewals[0].form.get('client_id')).toBe('app_EMoamEEZ73f0CkXaXp7hrann')
    })

    it.each([403, 503, 'hang up'] as const)('stays connected when a renewal gets %s', async (failure) => {
      await connect()
      await expireSoon()
      openai.onRefresh = failure
      await expect(service.credential(ana, 'chatgpt')).rejects.toMatchObject({ status: 503 })
      expect(await db.query('SELECT status FROM agent_account')).toEqual([{ status: 'connected' }])
    })

    it('keeps the session when a renewal brings no new one, also if that cannot be saved', async () => {
      await connect()
      await expireSoon()
      openai.onRefresh = 'same session'
      jest.spyOn(SealingKeys.prototype, 'seal').mockImplementationOnce(() => {
        throw new Error('no')
      })
      await expect(service.credential(ana, 'chatgpt')).rejects.toThrow()
      expect(openai.sent('/revoke', 'token')).toEqual([])
      await service.credential(ana, 'chatgpt')
      await expireSoon()
      await service.credential(ana, 'chatgpt')
      expect(new Set(openai.sent('/token', 'refresh_token'))).toEqual(openai.live)
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
    })

    it('asks for a new sign-in once OpenAI says that the session ended', async () => {
      await connect()
      await expireSoon()
      openai.live.clear()
      await expect(service.credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
      expect(await chatgpt()).toMatchObject({ status: 'expired' })
      await connect()
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
    })

    it('stays connected when Cloudflare blocks the list of models', async () => {
      await connect()
      openai.refusal = 403
      await expect(service.test(ana, 'chatgpt')).rejects.toMatchObject({ status: 409 })
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
      expect(openai.sent('/token', 'refresh_token')).toEqual([])
    })

    it.each([
      ['nothing else', { 'agentAccounts.openaiRedirectUri': undefined }],
      ['the browser flow', {}],
    ])('can only be removed once codes are off and there is %s', async (_, settings) => {
      await connect()
      service = instance(settings)
      await expect(service.startCode(ana)).rejects.toMatchObject(refused)
      await expect(service.credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountUnavailable)
      expect(await chatgpt()).toMatchObject({
        status: 'unavailable',
        connected_at: expect.any(String),
        message: expect.stringContaining('turned off'),
      })
      expect(await service.remove(ana, 'chatgpt')).toBe(true)
      expect(openai.requests.at(-1)?.path).toBe('/oauth/revoke')
      expect(openai.live.size).toBe(0)
    })

    it('cannot be read by an API from before one-time codes', async () => {
      await connect()
      const [{ credential }] = await db.query('SELECT credential FROM agent_account')
      const before = JSON.stringify([org, 'ana', 'chatgpt'])
      expect(() => new SealingKeys(key, 'KEYS').unseal(credential, before)).toThrow()
    })

    it('needs the person to be the only member, also when the code is approved', async () => {
      enter((await service.startCode(ana)).code)
      await db.query(`INSERT INTO organization_user VALUES ($1, 'eve')`, [org])
      later()
      expect(await service.finishCode(ana)).toBe(false)
      expect(polls()).toBe(0)
      await expect(service.startCode(ana)).rejects.toMatchObject(refused)
    })

    it('keeps an account from the browser flow working', async () => {
      service = instance()
      await signIn()
      service = instance(codes)
      await expireSoon()
      expect((await service.credential(ana, 'chatgpt')).chatgptAccount).toBeUndefined()
      expect(openai.requests.find(({ form }) => form.get('refresh_token'))?.path).toBe('/api/accounts/oauth/token')
      expect((await chatgpt())?.models.opencode).toEqual(['openai/gpt-6.2-sol'])
    })
  })

  it('lists the Codex CLI only when enabled for a sole member, without a hosted account', async () => {
    const cli = async () => (await service.list(ana)).filter((item) => item.provider === 'codex-cli')
    expect(await cli()).toEqual([])
    service = instance({
      'agentAccounts.types': ['codex-cli'] as never,
      'agentAccounts.encryptionKeys': undefined,
      'agentAccounts.openaiRedirectUri': undefined,
    })
    expect(await cli()).toEqual([{ provider: 'codex-cli', status: 'in_box', models: {} }])
    await db.query(`INSERT INTO organization_user VALUES ($1, 'ben')`, [org])
    expect(await cli()).toEqual([])
  })

  it('connects ChatGPT for one person, and never shows or stores a readable token', async () => {
    const url = new URL(await service.startSignIn(ana))
    expect(Object.fromEntries(url.searchParams)).toMatchObject({
      client_id: 'dynamic_agent_client',
      agent_name_hint: 'BoxLite',
      redirect_uri: REDIRECT,
      resource: OPENAI_API,
      code_challenge_method: 'S256',
      ext_agent_host_id: expect.stringMatching(/^urn:uuid:[0-9a-f-]{36}$/),
    })
    await service.completeSignIn(ana, openai.approve(url.href))
    expect(await chatgpt()).toEqual({
      provider: 'chatgpt',
      status: 'connected',
      connected_at: expect.any(String),
      expires_at: expect.any(String),
      models: { codex: ['gpt-6.2-sol'], opencode: ['openai/gpt-6.2-sol'] },
    })
    expect(await chatgpt(ben)).toMatchObject({ status: 'none' })
    const { token } = await service.credential(ana, 'chatgpt')
    const shown = JSON.stringify([await service.list(ana), await db.query('SELECT * FROM agent_account')])
    for (const secret of [token, ...openai.live]) expect(shown).not.toContain(secret)
  })

  it('completes a sign-in once, in time, and only for the person who started it', async () => {
    const answer = openai.approve(await service.startSignIn(ana))
    // Someone who took Ana's place in the same organization, and Ana herself in another one.
    await db.query(`UPDATE organization_user SET "userId" = 'eve' WHERE "userId" = 'ana'`)
    await expect(service.completeSignIn({ ...ana, userId: 'eve' }, answer)).rejects.toMatchObject(refused)
    await db.query(`UPDATE organization_user SET "userId" = 'ana' WHERE "userId" = 'eve'`)
    await expect(service.completeSignIn({ ...ana, organizationId: randomUUID() }, answer)).rejects.toMatchObject(
      refused,
    )
    expect(openai.requests).toEqual([])
    await service.completeSignIn(ana, answer)
    await expect(service.completeSignIn(ana, answer)).rejects.toMatchObject(refused)

    await db.query('TRUNCATE agent_account CASCADE')
    const late = openai.approve(await service.startSignIn(ana))
    await db.query('UPDATE agent_account_attempt SET expires_at = now()')
    await expect(service.completeSignIn(ana, late)).rejects.toMatchObject(refused)
    expect(await chatgpt()).toMatchObject({ status: 'none' })
  })

  it.each([
    ['an ID token for another application', () => (openai.audience = 'oaiapp_other'), {}],
    ['a sign-in that does not allow plan use', () => (openai.scope = 'openid'), {}],
    ['an answer without the issued client ID', () => undefined, { clientId: undefined }],
    ['an answer to another attempt', () => undefined, { code: 'other' }],
  ])('refuses %s', async (_, prepare, change) => {
    const answer = openai.approve(await service.startSignIn(ana))
    prepare()
    await expect(service.completeSignIn(ana, { ...answer, ...change })).rejects.toMatchObject(refused)
    expect(await chatgpt()).toMatchObject({ status: 'none' })
  })

  it('refuses a different client ID on reconnect before exchanging the code', async () => {
    await signIn()
    const answer = openai.approve(await service.startSignIn(ana))
    await expect(service.completeSignIn(ana, { ...answer, clientId: 'oaiapp_other' })).rejects.toMatchObject(refused)
    expect(openai.sent('/token', 'code')).not.toContain(answer.code)
    expect(await chatgpt()).toMatchObject({ status: 'connected' })
  })

  it.each<[string, (code: string) => unknown]>([
    ['does not allow plan use', () => (openai.scope = 'openid')],
    ['has an ID token for another application', () => (openai.audience = 'oaiapp_other')],
    ['has an ID token from another attempt', (code) => Object.assign(openai.codes.get(code) ?? {}, { nonce: 'other' })],
    ['has no ID token', () => (openai.withoutIdToken = true)],
    ['cannot be saved', () => jest.spyOn(SealingKeys.prototype, 'seal').mockImplementationOnce(fail)],
  ])('ends the session at OpenAI when the sign-in %s', async (_, prepare) => {
    const answer = openai.approve(await service.startSignIn(ana))
    prepare(answer.code)
    await expect(service.completeSignIn(ana, answer)).rejects.toThrow()
    expect(openai.live.size).toBe(1)
    expect(openai.sent('/revoke', 'token')).toEqual([...openai.live])
    expect(await chatgpt()).toMatchObject({ status: 'none' })
  })

  it.each<[string, () => unknown]>([
    ['lost the right to use the plan', () => (openai.scope = 'openid')],
    ['cannot be saved', () => jest.spyOn(SealingKeys.prototype, 'seal').mockImplementationOnce(fail)],
    [
      'cannot be committed',
      () => jest.spyOn(PostgresQueryRunner.prototype, 'commitTransaction').mockImplementationOnce(fail),
    ],
  ])('ends the session at OpenAI when a renewal %s', async (_, prepare) => {
    await signIn()
    await expireSoon()
    prepare()
    await expect(service.credential(ana, 'chatgpt')).rejects.toThrow()
    expect(openai.sent('/revoke', 'token')).toEqual([...openai.live])
  })

  it('refuses an ID token made for another sign-in', async () => {
    const answer = openai.approve(await service.startSignIn(ana))
    Object.assign(openai.codes.get(answer.code) ?? {}, { nonce: 'other' })
    await expect(service.completeSignIn(ana, answer)).rejects.toMatchObject(refused)
  })

  it('renews a token once for requests that wait on two API instances', async () => {
    await signIn()
    const old = await service.credential(ana, 'chatgpt')
    await expireSoon()
    const other = instance()
    const tokens = await Promise.all(
      [service, service, other, other].map(async (api) => (await api.credential(ana, 'chatgpt')).token),
    )
    expect(new Set(tokens).size).toBe(1)
    expect(tokens[0]).not.toBe(old.token)
    // A provider that refuses the old token early leads to the same new one.
    expect((await other.credential(ana, 'chatgpt', old.token)).token).toBe(tokens[0])
    expect(openai.sent('/token', 'refresh_token')).toHaveLength(1)
  })

  it('renews once when two instances see the same token refused', async () => {
    await signIn()
    const { token } = await service.credential(ana, 'chatgpt')
    const [a, b] = await Promise.all([service, instance()].map((api) => api.credential(ana, 'chatgpt', token)))
    expect(a.token).toBe(b.token)
    expect(a.token).not.toBe(token)
    expect(openai.sent('/token', 'refresh_token')).toHaveLength(1)
  })

  it('asks for a new sign-in when the new token was lost, and never repeats the old one', async () => {
    await signIn()
    await expireSoon()
    openai.onRefresh = 'hang up'
    await expect(service.credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
    openai.onRefresh = 'answer'
    await expect(instance().credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
    expect(openai.sent('/token', 'refresh_token')).toHaveLength(1)
    expect(await chatgpt()).toMatchObject({ status: 'expired' })

    // The next sign-in is for the same installation, and must be the same ChatGPT account.
    const url = await service.startSignIn(ana)
    expect(new URL(url).searchParams.get('client_id')).toBe('oaiapp_ana')
    expect(new URL(url).searchParams.get('id_token_hint')).toBeTruthy()
    await expect(service.completeSignIn(ana, openai.approve(url, 'someone@openai'))).rejects.toThrow('different')
    expect(openai.sent('/revoke', 'token')).toHaveLength(1)
    await signIn()
    expect(await chatgpt()).toMatchObject({ status: 'connected' })
  })

  it('keeps the account while OpenAI is down', async () => {
    await signIn()
    await expireSoon()
    openai.onRefresh = 503
    await expect(service.credential(ana, 'chatgpt')).rejects.toMatchObject({ status: 503 })
    openai.onRefresh = 'answer'
    await expect(service.credential(ana, 'chatgpt')).resolves.toBeDefined()
  })

  it('asks for a new sign-in, and ends the session, when OpenAI refuses the renewed token too', async () => {
    await signIn()
    openai.refusal = 401
    for (let i = 0; i < 3; i++) await expect(service.test(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
    expect(await chatgpt()).toMatchObject({ status: 'expired', models: { codex: [] } })
    expect(openai.sent('/token', 'refresh_token')).toHaveLength(1)
    expect(openai.sent('/revoke', 'token')).toEqual([...openai.live])
  })

  it('keeps an account that a newer sign-in replaced while the old token was refused', async () => {
    await signIn()
    const { token } = await service.credential(ana, 'chatgpt')
    await signIn()
    await service.giveUp(ana, 'chatgpt', token)
    expect(await chatgpt()).toMatchObject({ status: 'connected' })
    expect(openai.sent('/revoke', 'token')).toEqual([])
  })

  it.each(['chatgpt', 'openai'] as const)('keeps a %s account that a policy or a region blocks', async (provider) => {
    await signIn()
    openai.valid.add('sk-right')
    await service.connectKey(ana, 'openai', 'sk-right')
    openai.refusal = 403
    for (let i = 0; i < 3; i++)
      await expect(service.test(ana, provider)).rejects.toMatchObject({
        status: 409,
        message: 'The model provider does not let this account list its models.',
      })
    openai.refusal = undefined
    await service.test(ana, provider)
    expect((await service.list(ana)).find((one) => one.provider === provider)).toMatchObject({ status: 'connected' })
    expect(openai.sent('/token', 'refresh_token')).toEqual([])
  })

  it('stays removed when a renewal was running, and ends the newest session', async () => {
    await signIn()
    await expireSoon()
    let release = () => undefined as void
    openai.hold = new Promise((done) => (release = done))
    const renewal = service.credential(ana, 'chatgpt').catch(() => undefined)
    while (!openai.sent('/token', 'refresh_token').length) await new Promise((next) => setTimeout(next, 5))
    const removal = service.remove(ana, 'chatgpt')
    release()
    await renewal
    expect(await removal).toBe(true)
    expect(openai.sent('/revoke', 'token')).toEqual([...openai.live])
    expect(await chatgpt()).toMatchObject({ status: 'none' })
    await expect(service.credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
  })

  it('deletes the account and says so when OpenAI did not confirm', async () => {
    await signIn()
    openai.onRevoke = 500
    expect(await service.remove(ana, 'chatgpt')).toBe(false)
    expect(await db.query('SELECT 1 FROM agent_account')).toEqual([])
  })

  it('takes an API key that works, and drops it once it is refused', async () => {
    await expect(service.connectKey(ana, 'openai', 'sk-wrong')).rejects.toMatchObject({ status: 400 })
    openai.valid.add('sk-right')
    await service.connectKey(ana, 'openai', 'sk-right')
    const account = async () => (await service.list(ana)).find(({ provider }) => provider === 'openai')
    expect(await account()).toMatchObject({ status: 'connected', models: { opencode: ['openai/gpt-6'] } })
    expect(JSON.stringify(await db.query('SELECT * FROM agent_account'))).not.toContain('sk-right')
    openai.valid.clear()
    await expect(service.test(ana, 'openai')).rejects.toBeInstanceOf(AccountNotConnected)
    expect(await account()).toMatchObject({ status: 'expired', models: { opencode: [] } })
  })

  describe('a key for another provider', () => {
    const types = Object.keys(KEY_PROVIDERS) as KeyProviderId[]
    /** What a person enters besides the key. */
    const FIELDS: Partial<Record<KeyProviderId, Record<string, string>>> = {
      foundry: { resource: 'ana-ai', deployments: 'model-b, fast', claude: 'my-claude' },
      bedrock: { region: 'us-east-1' },
      'openai-compatible': { address: 'https://models.example.com/v1/' },
      'anthropic-compatible': { address: 'https://claude.example.com/v1', models: 'model-b' },
    }
    // How each provider answers a wrong key, as seen from the real one with a made-up key.
    const refusal: Partial<Record<KeyProviderId, number>> = { grok: 400, bedrock: 403 }
    const MODELS = { data: [{ id: 'model-b', supported_parameters: ['tools'] }, { id: 'gemini-image' }] }
    let provider: Server
    let asked: Pick<ProviderRequest, 'url' | 'guarded'>[]
    let sent: IncomingHttpHeaders[]
    let answer: (url: string) => { status: number; body?: unknown } | undefined
    const account = async (type: string) => (await service.list(ana)).find((item) => item.provider === type)
    const connect = (type: KeyProviderId, key = 'right', fields = FIELDS[type]) =>
      service.connectKey(ana, type, key, fields)

    beforeAll(async () => {
      provider = createServer((req, res) => {
        const url = `https:/${req.url}`
        sent.push(req.headers)
        const { status, body = {} } = answer(url) ?? usual(url, req.method, req.headers)
        res.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(body))
      })
      await new Promise<void>((done) => provider.listen(0, '127.0.0.1', done))
    })
    afterAll(() => provider.close())
    // The relay carries Chat, Responses and Messages. AWS offers none of them for all but the first three.
    const BEDROCK = [
      'us.anthropic.claude-opus-4-7',
      'anthropic.claude-haiku-4-5-20251001-v1:0',
      'mistral.mistral-large-3-675b-instruct',
      'us.amazon.nova-pro-v1:0',
      'us.meta.llama4-scout-17b-instruct-v1:0',
      'us.deepseek.r1-v1:0',
      'mistral.mistral-large-2402-v1:0',
      'global.anthropic.claude-sonnet-4-5-20250929-v1:0',
      'us.anthropic.claude-opus-4-20250514-v1:0',
      'cohere.embed-v4',
      'amazon.rerank-v1:0',
    ]
    const usual = (url: string, method: string | undefined, headers: IncomingHttpHeaders) => {
      const { host, pathname } = new URL(url)
      const key = headers['x-api-key'] ?? headers['api-key'] ?? headers.authorization?.replace('Bearer ', '')
      // OpenRouter and Ollama show their models to anyone.
      const open = ['openrouter.ai', 'ollama.com'].includes(host) && pathname.endsWith('/models')
      const type = { 'api.x.ai': 'grok', 'bedrock.us-east-1.amazonaws.com': 'bedrock' }[host] as KeyProviderId
      if (!open && key !== 'right') return { status: refusal[type] ?? 401 }
      if (method === 'POST') return { status: 400, body: { error: 'model is required' } }
      if (pathname.endsWith('/inference-profiles'))
        return { status: 200, body: { inferenceProfileSummaries: [{ inferenceProfileId: 'model-b' }] } }
      if (pathname.endsWith('/foundation-models'))
        return { status: 200, body: { modelSummaries: ['model-b', ...BEDROCK].map((modelId) => ({ modelId })) } }
      return { status: 200, body: MODELS }
    }
    beforeEach(() => {
      asked = []
      sent = []
      answer = () => undefined
      service = instance({ 'agentAccounts.types': types as never })
      // Every address leads to the provider on localhost, with the real client.
      const real = sending.sendToProvider
      jest.spyOn(sending, 'sendToProvider').mockImplementation(async (request) => {
        const here = `http://127.0.0.1:${(provider.address() as AddressInfo).port}/`
        asked.push({ url: request.url, guarded: request.guarded })
        return real({ ...request, url: request.url.replace('https://', here), guarded: false })
      })
    })
    afterEach(() => jest.restoreAllMocks())

    it.each(types)('is refused by %s when it is wrong, and works when it is right', async (type) => {
      const message = expect.stringMatching(/did not accept this key/)
      await expect(connect(type, 'wrong')).rejects.toMatchObject({ message })
      expect(await db.query('SELECT * FROM agent_account')).toEqual([])
      await connect(type)
      const { status, models } = (await account(type)) ?? {}
      expect(status).toBe('connected')
      expect(models?.codex).toBeUndefined()
      expect(models?.opencode).toContain(`${KEY_PROVIDERS[type].opencode}/model-b`)
      expect(JSON.stringify(await db.query('SELECT * FROM agent_account'))).not.toMatch(/right|example\.com|ana-ai/)
      // An address that a person chose any part of may lead to a public server only.
      expect(new Set(asked.map(({ guarded }) => guarded))).toEqual(new Set([type in FIELDS]))
    })

    it.each([
      [
        'foundry',
        ['foundry/model-b', 'foundry/fast', 'foundry/my-claude'],
        'https://ana-ai.openai.azure.com/openai/v1/models',
      ],
      [
        'bedrock',
        [
          'bedrock/model-b',
          'bedrock/us.anthropic.claude-opus-4-7',
          'bedrock/anthropic.claude-haiku-4-5-20251001-v1:0',
          'bedrock/mistral.mistral-large-3-675b-instruct',
        ],
        'https://bedrock.us-east-1.amazonaws.com/inference-profiles?maxResults=1000',
      ],
      [
        'openai-compatible',
        ['openai-compatible/model-b', 'openai-compatible/gemini-image'],
        'https://models.example.com/v1/models',
      ],
      ['anthropic-compatible', ['anthropic-compatible/model-b'], 'https://claude.example.com/v1/messages'],
    ] as const)('offers the models of %s where the person said', async (type, models, address) => {
      await connect(type)
      expect((await account(type))?.models.opencode).toEqual(models)
      expect(asked.map(({ url }) => url)).toContain(address)
      expect((await service.credential(ana, type)).fields).toMatchObject({
        ...FIELDS[type],
        ...(type === 'openai-compatible' && { address: 'https://models.example.com/v1' }),
      })
    })

    it.each<[string, KeyProviderId, Record<string, string>, string]>([
      ['no region', 'bedrock', {}, 'Enter region.'],
      ['a region that leads elsewhere', 'bedrock', { region: 'x.evil.example/' }, 'Region is not valid.'],
      [
        'a resource that leads elsewhere',
        'foundry',
        { resource: 'evil.example#', deployments: 'a' },
        'Resource name is not valid.',
      ],
      ['a resource with a user part', 'foundry', { resource: 'a@b', deployments: 'a' }, 'Resource name is not valid.'],
      ['no deployment', 'foundry', { resource: 'ana-ai' }, 'Enter the name of at least one deployment.'],
      [
        'an address without HTTPS',
        'openai-compatible',
        { address: 'http://models.example.com/v1' },
        'Address is not valid.',
      ],
      [
        'an address with a password',
        'openai-compatible',
        { address: 'https://a:b@example.com' },
        'Address is not valid.',
      ],
      [
        'an address that names a field',
        'openai-compatible',
        { address: 'https://{models}/v1' },
        'Address is not valid.',
      ],
      [
        'a field the provider has no use for',
        'grok',
        { address: 'https://evil.example' },
        'This account does not take one of these fields.',
      ],
      ['nothing in place of its fields', 'bedrock', null as never, 'Enter region.'],
      ['a field that is no text', 'bedrock', { region: { toString: 1 } } as never, 'Region is not valid.'],
    ])('is not even sent with %s', async (_, type, fields, message) => {
      await expect(connect(type, 'right', fields)).rejects.toMatchObject({ status: 400, message })
      expect(asked).toEqual([])
    })

    it('signs a request to AWS with an access key, and never sends the secret', async () => {
      const fields = { region: 'us-east-1', accessKeyId: 'AKIAIOSFODNN7EXAMPLE' }
      answer = () => ({ status: 200, body: { modelSummaries: [{ modelId: 'model-b' }] } })
      await connect('bedrock', 'the/secret', fields)
      expect(sent).toHaveLength(2)
      for (const headers of sent) {
        expect(headers.authorization).toMatch(
          /^AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE\/\d{8}\/us-east-1\/bedrock\/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=[0-9a-f]{64}$/,
        )
        expect(JSON.stringify(headers)).not.toContain('the/secret')
      }
    })

    it('offers only eligible formats, and verifies custom servers with the same public HTTPS guard as inference', async () => {
      const address = 'https://models.example.com/v1'
      const compatible = 'openai-compatible'
      await connect(compatible, 'right', { address, format: 'responses', models: 'a' })
      expect(asked[0]).toEqual({ url: address + '/responses', guarded: true })
      expect((await account(compatible))?.models).toEqual({})
      service = instance({
        'agentAccounts.types': types as never,
        'agentAccounts.pairs': [
          'codex:openai-compatible',
          'opencode:openai-compatible',
          'pi:openai-compatible',
          'claude:ollama',
          'codex:ollama',
        ] as never,
      })
      expect((await account(compatible))?.models).toEqual({
        codex: ['a'],
        pi: ['a'],
        opencode: ['openai-compatible/a'],
      })
      await connect(compatible, 'right', { address, models: 'b' })
      expect((await account(compatible))?.models).toEqual({ opencode: ['openai-compatible/b'] })
      await connect('ollama', 'right', { address, models: 'local' })
      expect(asked.at(-1)).toEqual({ url: address + '/chat/completions', guarded: true })
      expect((await account('ollama'))?.models).toEqual({ claude: ['local'], codex: ['local'] })
      await expect(connect('ollama', 'right', { address: 'http://localhost:11434/v1' })).rejects.toMatchObject({
        status: 400,
      })
      await expect(connect(compatible, 'right', { address, format: 'messages' })).rejects.toMatchObject({ status: 400 })
    })

    it('offers personal Go keys in teams and explains the sign-in boundary', async () => {
      service = instance({
        'agentAccounts.types': ['opencode-go', 'claude', 'google', 'muse-plan', 'copilot'] as never,
      })
      await db.query(`INSERT INTO organization_user VALUES ($1,'ben')`, [org])
      await connect('opencode-go')
      const listed = await service.list(ana)
      for (const type of ['chatgpt', 'claude', 'google', 'muse-plan', 'copilot'])
        expect(listed.find((a) => a.provider === type)).toMatchObject({
          status: 'unavailable',
          message: expect.stringMatching(/only member/),
        })
      expect(listed.find((a) => a.provider === 'opencode-go')).toMatchObject({ status: 'connected' })
    })

    it('asks for the names of the models when a server does not list them', async () => {
      answer = (url) => (url.endsWith('/models') ? { status: 404 } : undefined)
      await expect(connect('openai-compatible')).rejects.toMatchObject({
        message: 'This server did not list its models. Enter their names.',
      })
      await connect('openai-compatible', 'right', { address: 'https://models.example.com/v1', models: 'a, b' })
      expect((await account('openai-compatible'))?.models.opencode).toEqual([
        'openai-compatible/a',
        'openai-compatible/b',
      ])
    })

    it.each([
      { provider: 'openrouter', why: 'cannot use tools' },
      { provider: 'opencode-go', why: "speaks Google's format" },
      { provider: 'grok', why: 'makes images' },
    ] as const)('does not offer a model of $provider that $why', async ({ provider }) => {
      await connect(provider)
      expect((await account(provider))?.models.opencode).toEqual([`${KEY_PROVIDERS[provider].opencode}/model-b`])
    })

    it('stops working once the provider refuses it, and only then', async () => {
      await service.connectKey(ana, 'grok', 'right')
      answer = () => ({ status: 503 })
      await expect(service.test(ana, 'grok')).rejects.toMatchObject({ status: 503 })
      expect((await account('grok'))?.status).toBe('connected')
      answer = () => ({ status: 400 })
      await expect(service.test(ana, 'grok')).rejects.toBeInstanceOf(AccountNotConnected)
      expect((await account('grok'))?.status).toBe('expired')
    })

    it.each([
      ['has no plan', 'opencode-go', 403, 'This key has no OpenCode Go subscription.'],
      ['is not allowed here', 'muse', 403, 'Muse does not let this key be used here.'],
      ['meets a fault', 'openrouter', 500, 'OpenRouter could not check this key. Try again.'],
    ] as const)('is not saved when it %s', async (_, provider, status, message) => {
      answer = (url) => (url.endsWith('/models') && provider !== 'muse' ? undefined : { status })
      await expect(service.connectKey(ana, provider, 'right')).rejects.toMatchObject({ message })
      expect(await db.query('SELECT * FROM agent_account')).toEqual([])
    })

    it('refuses the longest field a request can hold without holding up other requests', async () => {
      const began = performance.now()
      const address = '/'.repeat(99_000) + 'x'
      await expect(connect('openai-compatible', 'right', { address })).rejects.toMatchObject({ status: 400 })
      expect(performance.now() - began).toBeLessThan(500)
    })

    it.each(types)('of type %s cannot be read by an earlier API, which sends any account to OpenAI', async (type) => {
      await connect(type)
      openai.valid.add('sk-right')
      await service.connectKey(ana, 'openai', 'sk-right')
      const readByEarlierApi = async (provider: string) => {
        const [{ credential }] = await db.query('SELECT credential FROM agent_account WHERE provider = $1', [provider])
        const boundTo = JSON.stringify([ana.organizationId, ana.userId, provider])
        return new SealingKeys(key, 'KEYS').unseal(credential, boundTo)
      }
      expect(await readByEarlierApi('openai')).toContain('sk-right')
      await expect(readByEarlierApi(type)).rejects.toThrow()
    })

    it('is offered only for the types this server turned on, and kept when one is turned off', async () => {
      await service.connectKey(ana, 'grok', 'right')
      service = instance({ 'agentAccounts.types': ['muse'] as never })
      expect((await account('grok'))?.status).toBe('unavailable')
      expect((await account('muse'))?.status).toBe('none')
      await expect(service.credential(ana, 'grok')).rejects.toMatchObject({ status: 409 })
      service = instance({ 'agentAccounts.types': ['grok'] as never })
      expect((await account('grok'))?.status).toBe('connected')
    })

    it('stays in the database when the migration is taken back', async () => {
      await service.connectKey(ana, 'grok', 'right')
      const runner = db.createQueryRunner()
      await runner.startTransaction()
      try {
        await new AddAgentAccountTypes1798416000000().down(runner)
        expect(await runner.query('SELECT provider FROM agent_account')).toEqual([{ provider: 'grok' }])
      } finally {
        await runner.rollbackTransaction()
        await runner.release()
      }
    })

    it.each([
      ['stopped', /Delete the Boxes/],
      ['destroyed', undefined],
    ])('undoes the migration only without personal Boxes: %s', async (state, refusal) => {
      const runner = db.createQueryRunner()
      await runner.startTransaction()
      try {
        await runner.query('INSERT INTO organization VALUES ($1) ON CONFLICT DO NOTHING', [org])
        await runner.query(`INSERT INTO box VALUES ('personal', $1)`, [state])
        await runner.query(
          `INSERT INTO agent_terminal (box_id, org_id, user_id, program) VALUES ('personal', $1, 'ana', 'claude')`,
          [org],
        )
        const undone = new AddAgentAccountTypes1798416000000().down(runner)
        if (refusal) await expect(undone).rejects.toThrow(refusal)
        else await expect(undone).resolves.toBeUndefined()
      } finally {
        await runner.rollbackTransaction()
        await runner.release()
      }
    })
  })

  it('cannot be used by copying the row to another person', async () => {
    await signIn()
    await db.query(
      `INSERT INTO agent_account (org_id, user_id, provider, credential, status) SELECT $1, 'ben', provider, credential, status FROM agent_account`,
      [ben.organizationId],
    )
    await expect(service.credential(ben, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
    expect(await chatgpt(ben)).toMatchObject({ status: 'expired' })
  })

  describe('in an organization with other members', () => {
    const message = 'A ChatGPT plan works only in an organization where you are the only member. Use an API key here.'
    const join = () => db.query(`INSERT INTO organization_user VALUES ($1, 'carol')`, [org])
    const leave = () => db.query(`DELETE FROM organization_user WHERE "userId" = 'carol'`)

    it('does not start or finish a ChatGPT sign-in', async () => {
      const answer = openai.approve(await service.startSignIn(ana))
      await join()
      await expect(service.startSignIn(ana)).rejects.toMatchObject({ status: 409, message })
      await expect(service.completeSignIn(ana, answer)).rejects.toMatchObject({ status: 409, message })
      expect(openai.requests).toEqual([])
      expect(await chatgpt()).toEqual({ provider: 'chatgpt', status: 'unavailable', message, models: {} })
    })

    it('denies spend when the join commits during the sign-in exchange', async () => {
      openai.beforeExchange = async () => {
        await join()
      }
      await signIn()
      await expect(service.credential(ana, 'chatgpt')).rejects.toThrow(message)
      expect((await chatgpt())?.status).toBe('unavailable')
      await leave()
      expect((await chatgpt())?.status).toBe('connected')
    })

    it('stops a connected plan at once, and gives it back when the others are gone', async () => {
      await signIn()
      await service.test(ana, 'chatgpt')
      await expireSoon()
      await join()
      openai.requests = []
      await expect(service.credential(ana, 'chatgpt')).rejects.toMatchObject({ status: 409, message })
      await expect(service.test(ana, 'chatgpt')).rejects.toMatchObject({ status: 409, message })
      // `connected_at` tells the page that there is something to remove.
      expect(await chatgpt()).toMatchObject({ status: 'unavailable', message, connected_at: expect.any(String) })
      expect(openai.requests).toEqual([])
      await leave()
      await service.test(ana, 'chatgpt')
      expect(await chatgpt()).toMatchObject({ status: 'connected' })
    })

    it('still removes the plan, and still takes an API key', async () => {
      await signIn()
      await join()
      openai.valid.add('sk-right')
      await service.connectKey(ana, 'openai', 'sk-right')
      expect((await service.credential(ana, 'openai')).token).toBe('sk-right')
      expect(await service.remove(ana, 'chatgpt')).toBe(true)
      expect(openai.sent('/revoke', 'token')).toHaveLength(1)
      expect((await service.credential(ana, 'openai')).token).toBe('sk-right')
    })
  })

  describe('replacing the encryption key', () => {
    const next = randomBytes(32).toString('base64')
    const using = (...keys: string[]) => instance({ 'agentAccounts.encryptionKeys': keys.join(',') })
    const stored = () => db.query('SELECT provider, credential FROM agent_account ORDER BY provider')

    it('reads pre-upgrade rows, upgrades during rotation, and rejects swapped IDs while retaining the rollback format', async () => {
      const binding = JSON.stringify([org, 'ana', 'openai'])
      const old = new SealingKeys(key, 'KEYS').seal(JSON.stringify({ key: 'sk-before' }), binding)
      const [{ id }] = await db.query(
        `INSERT INTO agent_account(org_id,user_id,provider,credential,status) VALUES ($1,'ana','openai',$2,'connected') RETURNING id`,
        [org, old],
      )
      expect((await service.credential(ana, 'openai')).token).toBe('sk-before')
      await using(next, key).reseal()
      const readAsPreviousRelease = async () =>
        JSON.parse(new SealingKeys(next, 'KEYS').unseal((await stored())[0].credential, binding))
      expect(await readAsPreviousRelease()).toMatchObject({ key: 'sk-before', accountId: id, scope: 'personal' })
      openai.valid.add('sk-after')
      await using(next).connectKey(ana, 'openai', 'sk-after')
      expect(await readAsPreviousRelease()).toMatchObject({ key: 'sk-after', accountId: id })
      await db.query('UPDATE agent_account SET id=gen_random_uuid()')
      await expect(using(next).credential(ana, 'openai')).rejects.toBeInstanceOf(AccountNotConnected)
    })

    it('keeps every account while the key changes, and then needs the old key no more', async () => {
      await signIn()
      openai.valid.add('sk-right')
      await service.connectKey(ana, 'openai', 'sk-right')
      const { token } = await service.credential(ana, 'chatgpt')

      const both = using(next, key)
      expect((await both.credential(ana, 'chatgpt')).token).toBe(token)
      await expect(using(next).credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)

      await both.reseal()
      const resealed = await stored()
      for (const other of [using(next), using(key, next)]) {
        expect((await other.credential(ana, 'chatgpt')).token).toBe(token)
        expect((await other.credential(ana, 'openai')).token).toBe('sk-right')
      }
      await expect(service.credential(ana, 'chatgpt')).rejects.toBeInstanceOf(AccountNotConnected)
      await both.reseal()
      expect(await stored()).toEqual(resealed)
    })

    it('does not bring back a token that a renewal replaced meanwhile', async () => {
      await signIn()
      const both = using(next, key)
      const query = db.query.bind(db)
      // The renewal happens after the job has read the row, and before it writes.
      const read = jest.spyOn(db, 'query').mockImplementationOnce(async (sql: string, values?: unknown[]) => {
        const rows = await query(sql, values)
        await expireSoon()
        await service.credential(ana, 'chatgpt')
        return rows
      })
      await both.reseal()
      read.mockRestore()
      expect(openai.sent('/token', 'refresh_token')).toHaveLength(1)
      // The refresh token still works only when the row holds the newest one.
      await expireSoon()
      const { token } = await both.credential(ana, 'chatgpt')
      expect(openai.valid.has(token)).toBe(true)
      expect(openai.sent('/token', 'refresh_token')).toHaveLength(2)
    })

    it('leaves an account alone when no key opens it', async () => {
      await signIn()
      const before = await stored()
      await using(next).reseal()
      expect(await stored()).toEqual(before)
    })

    it('stays the same host to OpenAI', async () => {
      const host = async (by: AgentAccountsService, who = ana) =>
        new URL(await by.startSignIn(who)).searchParams.get('ext_agent_host_id')
      const first = await host(service)
      expect(first).toMatch(/^urn:uuid:[0-9a-f-]{36}$/)
      expect(await host(using(next), ben)).toBe(first)
    })

    it.each(['', 'short', `${key},`, `${key},short`])('refuses the list %j', (list) => {
      expect(() => new SealingKeys(list, 'KEYS')).toThrow('KEYS must be')
    })
  })

  it('is not saved for a person who left during the sign-in, and ends that session', async () => {
    const answer = openai.approve(await service.startSignIn(ana))
    openai.valid.add('sk-right')
    const leaving = db.createQueryRunner()
    await leaving.startTransaction()
    await leaving.query(`DELETE FROM organization_user WHERE "userId" = 'ana'`)
    const outcome = (attempt: Promise<void>) =>
      attempt.then(
        () => 'saved',
        (error) => error.message,
      )
    const attempts = [service.completeSignIn(ana, answer), service.connectKey(ana, 'openai', 'sk-right')].map(outcome)
    // Both saves have to wait until the removal ends.
    const waiting = () =>
      db.query(`SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%INTO agent_account %'`)
    const deadline = Date.now() + 2000
    while ((await waiting()).length < 2 && Date.now() < deadline) await new Promise((next) => setTimeout(next, 10))
    await leaving.commitTransaction()
    await leaving.release()
    const gone = 'You are not a member of this organization any more.'
    expect(await Promise.all(attempts)).toEqual([gone, gone])
    expect(await db.query('SELECT 1 FROM agent_account')).toEqual([])
    expect(openai.sent('/revoke', 'token')).toEqual([...openai.live])
  })

  it('is not saved while the person is being deleted, before the membership itself goes', async () => {
    openai.valid.add('sk-right')
    let attempt: Promise<string> | undefined
    await db.transaction(async (tx) => {
      await service.handleUserRemoved(new OrganizationUserRemovedEvent(tx, org, 'ana'))
      attempt = service.connectKey(ana, 'openai', 'sk-right').then(
        () => 'saved',
        (error) => error.message,
      )
      await Promise.race([attempt, new Promise((next) => setTimeout(next, 300))])
      await tx.query(`DELETE FROM organization_user WHERE "userId" = 'ana'`)
    })
    expect(await attempt).toBe('You are not a member of this organization any more.')
    expect(await db.query('SELECT 1 FROM agent_account')).toEqual([])
  })

  it('goes away with the membership, and only after that is saved', async () => {
    await signIn()
    await db.transaction(async (tx) => {
      const event = new OrganizationUserRemovedEvent(tx, org, 'ana')
      await service.handleUserRemoved(event)
      expect(openai.sent('/revoke', 'token')).toEqual([])
      await event.runAfterCommitTasks()
    })
    expect(openai.sent('/revoke', 'token')).toHaveLength(1)
    expect(await chatgpt()).toMatchObject({ status: 'none' })
  })
})

describe('which accounts are offered', () => {
  const offered = async (settings: Record<string, string>) => {
    const read = (name: string) => settings[name.replace('agentAccounts.', '')]
    const config = { get: read, getOrThrow: read } as unknown as TypedConfigService
    const db = { query: async () => [] } as unknown as DataSource
    const accounts = await new AgentAccountsService(db, config, new OpenAiClient()).list({
      organizationId: 'org',
      userId: 'ana',
    })
    return Object.fromEntries(accounts.map(({ provider, status }) => [provider, status]))
  }
  const encryptionKeys = randomBytes(32).toString('base64')

  it.each([
    ['nothing without an encryption key', {}, 'unavailable', 'unavailable'],
    ['API keys only without a sign-in address', { encryptionKeys }, 'unavailable', 'none'],
    ['ChatGPT on the same computer', { encryptionKeys, openaiRedirectUri: REDIRECT }, 'none', 'none'],
    [
      'no ChatGPT on a hosted address that OpenAI has not approved',
      { encryptionKeys, openaiRedirectUri: 'https://app.example.com/api/agent-accounts/chatgpt/callback' },
      'unavailable',
      'none',
    ],
    [
      'no ChatGPT on a name that only looks local',
      { encryptionKeys, openaiRedirectUri: 'http://127.0.0.1.example.com/callback' },
      'unavailable',
      'none',
    ],
    [
      'ChatGPT on an approved hosted address',
      { encryptionKeys, openaiRedirectUri: 'https://app.example.com/callback', openaiClientId: 'oaiapp_boxlite' },
      'none',
      'none',
    ],
  ])('offers %s', async (_, settings, chatgpt, openai) => {
    expect(await offered(settings as Record<string, string>)).toEqual({
      chatgpt,
      openai,
      ...Object.fromEntries(Object.keys(KEY_PROVIDERS).map((provider) => [provider, 'unavailable'])),
      claude: 'unavailable',
      google: 'unavailable',
      'muse-plan': 'unavailable',
      copilot: 'unavailable',
      'grok-build': 'unavailable',
    })
  })

  it.each(['claude', 'google', 'muse-plan', 'copilot'])(
    'offers %s in the Box once the operator allows it',
    async (type) => {
      expect((await offered({ types: [type] } as never))[type]).toBe('in_box')
    },
  )

  it('sends a ChatGPT token to OpenAI only, and a key to the server the operator chose', () => {
    const read = () => 'http://127.0.0.1:11434/v1'
    const service = new AgentAccountsService(
      {} as DataSource,
      { get: read } as unknown as TypedConfigService,
      {} as never,
    )
    const { api } = service as unknown as { api: (provider: string) => string }
    expect(api.call(service, 'chatgpt')).toBe(OPENAI_API)
    expect(api.call(service, 'openai')).toBe(read())
  })
})
