// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Test } from '@nestjs/testing'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import type { AddressInfo } from 'node:net'
import { DataSource } from 'typeorm'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { SealingKeys } from '../common/utils/sealed'
import type { TypedConfigService } from '../config/typed-config.service'
import { AgentConsole1798000000000 } from '../migrations/pre-deploy/1798000000000-agent-console-migration'
import { AddAgentAccountsAndStarts1798210800000 } from '../migrations/pre-deploy/1798210800000-add-agent-accounts-and-starts-migration'
import { AddAgentKeys1798502400000 } from '../migrations/pre-deploy/1798502400000-add-agent-keys-migration'
import { ClaudePlans1798862400000 } from '../migrations/pre-deploy/1798862400000-claude-plans-migration'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { AgentModelService } from '../agent-model/agent-model.service'
import { BoxModels } from '../agent-model/box-models.service'
import { AgentAccountsService } from './agent-accounts.service'
import { AgentKeysController } from './agent-keys.controller'
import { AgentKeysService } from './agent-keys.service'
import * as claude from './claude-oauth'
import * as provider from './key-provider.client'
import { CredentialRefused, OpenAiClient } from './openai.client'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `agent_keys_${process.pid}_${randomUUID().replaceAll('-', '')}`
const hash = (key: string) => createHash('sha256').update(key).digest('hex')
const org = randomUUID()
const person = (userId: string, role = 'member') =>
  ({ organizationId: org, userId, organizationUser: { role } }) as OrganizationAuthContext
const ana = person('ana', 'owner'),
  ben = person('ben')
const plan = (credential_id: string, ...fallback_ids: string[]) => ({
  agent: 'codex',
  account: 'openai' as const,
  model: 'gpt-6',
  credential_id,
  fallback_ids,
})
const input = (label: string) => ({ provider: 'openai', label, scope: 'personal' as const, key: `test-${label}` })
const shared = { ...input('team'), scope: 'organization' as const, allowed_models: ['gpt-6'] }

describeIfDatabase('named agent keys', () => {
  let db: DataSource
  let service: AgentKeysService
  const api = new OpenAiClient()
  const values: Record<string, unknown> = {
    'agentAccounts.encryptionKeys': randomBytes(32).toString('base64'),
    'agentAccounts.types': ['opencode-go', 'openai-compatible', 'foundry'],
    'agentAccounts.pairs': ['opencode:openai-compatible'],
  }
  const config = { get: (name: string) => values[name] } as unknown as TypedConfigService
  const migration = new AddAgentKeys1798502400000()
  const add = async (label: string) => (await service.create(ana, input(label))).id
  const savedKeys = async () => (await service.list(ana)).items.filter((item) => 'id' in item)
  const issue = async (id: string, ...others: string[]) => hash(await service.issue(ana, 'box', plan(id, ...others)))
  const activeGrant = async (key: string) => {
    const grant = await service.resolve(key)
    if (!grant) throw new Error('Expected an active grant')
    return grant
  }
  beforeAll(async () => {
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
    await db.query(`CREATE TABLE organization(id uuid PRIMARY KEY,suspended boolean DEFAULT false,"suspendedUntil" timestamptz);
      CREATE TABLE organization_user("organizationId" uuid, "userId" varchar, role text, PRIMARY KEY("organizationId","userId"));
      CREATE TABLE organization_role(id integer,permissions text[]);
      CREATE TABLE organization_role_assignment("organizationId" uuid, "userId" varchar,"roleId" integer);
      CREATE TABLE box(id varchar PRIMARY KEY,"organizationId" uuid,state text DEFAULT 'started',"desiredState" text DEFAULT 'started')`)
    await db.query('INSERT INTO organization(id) VALUES ($1)', [org])
    await db.query(`INSERT INTO organization_user VALUES ($1,'ana','owner'), ($1,'ben','member')`, [org])
    await db.query(`INSERT INTO organization_role VALUES (1,ARRAY['write:boxes'])`)
    await db.query(`INSERT INTO organization_role_assignment VALUES ($1,'ben',1)`, [org])
    const runner = db.createQueryRunner()
    await new AgentConsole1798000000000().up(runner)
    await new AddAgentAccountsAndStarts1798210800000().up(runner)
    jest.spyOn(api, 'models').mockResolvedValue(['gpt-6', 'gpt-5'])
    await new AgentAccountsService(db, config, api).connectKey(ana, 'openai', 'personal-before-migration')
    await migration.up(runner)
    await db.query(`CREATE TABLE "user"(id varchar PRIMARY KEY); INSERT INTO "user" VALUES ('ana'), ('ben')`)
    await new ClaudePlans1798862400000().up(runner)
    await runner.release()
    service = new AgentKeysService(db, config, api)
  })
  beforeEach(async () => {
    await db.query('TRUNCATE agent_key, box CASCADE')
    await db.query(`INSERT INTO box(id,"organizationId") VALUES ('box',$1)`, [org])
  })
  afterAll(async () => {
    jest.restoreAllMocks()
    if (!db?.isInitialized) return
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  })

  async function withKeyApi(run: (url: string, as: (user: OrganizationAuthContext) => void) => Promise<void>) {
    const before = process.env.AGENTS_CONSOLE_ENABLED
    let actor = ana
    const module = await Test.createTestingModule({
      controllers: [AgentKeysController],
      providers: [{ provide: AgentKeysService, useValue: service }],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: { switchToHttp: () => { getRequest: () => Record<string, unknown> } }) {
          context.switchToHttp().getRequest().user = actor
          return true
        },
      })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    const app = module.createNestApplication({ logger: false })
    await app.listen(0, '127.0.0.1')
    const url = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/v1/${org}/agent-keys`
    try {
      process.env.AGENTS_CONSOLE_ENABLED = 'true'
      await run(url, (user) => {
        actor = user
      })
    } finally {
      if (before === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
      else process.env.AGENTS_CONSOLE_ENABLED = before
      await app.close()
    }
  }

  describe('managed Claude plans', () => {
    const personal = { scope: 'personal', label: 'My Claude' } as const
    const team = { ...personal, scope: 'organization' } as const
    const model = 'claude-sonnet-4-6'
    const use = (credential_id: string) => ({ credential_id, model, account: 'claude-plan' as const, agent: 'claude' })
    const token = 'sk-ant-oat01-fixture'
    const session = {
      key: token,
      refresh: randomBytes(32).toString('hex'),
      scopes: ['user:profile', 'user:inference'],
      expiresAt: Date.now() + 3_600_000,
      refreshExpiresAt: Date.now() + 86_400_000,
    }
    const types = values['agentAccounts.types']
    beforeEach(async () => {
      values['agentAccounts.types'] = ['claude-plan']
      jest.spyOn(provider, 'keyModels').mockResolvedValue([model])
      await db.query('DELETE FROM agent_claude_policy')
    })
    afterEach(() => {
      values['agentAccounts.types'] = types
      jest.mocked(provider.keyModels).mockRestore()
      jest.spyOn(claude, 'renewClaude').mockRestore()
      jest.spyOn(claude, 'claudeUsage').mockRestore()
    })

    it('requires disconnection before rollback and accepts renewable grants after reapplying', async () => {
      const plans = new ClaudePlans1798862400000()
      const { id } = await service.saveClaude(ana, personal, session)
      const runner = db.createQueryRunner()
      try {
        await expect(plans.down(runner)).rejects.toThrow('Disconnect Claude subscriptions')
        await service.remove(ana, id, true)
        await plans.down(runner)
        await plans.up(runner)
      } finally {
        await runner.release()
      }
      const renewed = await service.saveClaude(ana, personal, session)
      const grant = hash(await service.issue(ana, 'box', use(renewed.id)))
      expect(await service.resolve(grant)).toMatchObject({ credential: { token } })
    })

    it('uses one sealed personal connection across organizations, then revokes both Boxes', async () => {
      const other = { ...ana, organizationId: randomUUID() }
      await db.query('INSERT INTO organization(id) VALUES ($1)', [other.organizationId])
      await db.query(`INSERT INTO organization_user VALUES ($1,'ana','owner')`, [other.organizationId])
      await db.query(`INSERT INTO box(id,"organizationId") VALUES ('other',$1)`, [other.organizationId])
      const { id } = await service.saveClaude(ana, personal, session)
      const listing = await service.list(other)
      expect(listing.items).toMatchObject([
        { id, scope: 'personal', models: { claude: [model] }, expires_at: expect.any(String), auto_renew: true },
        { provider: 'claude-plan', status: 'none' },
      ])
      expect(JSON.stringify(listing)).not.toContain(token)
      expect((await db.query('SELECT credential FROM agent_key'))[0].credential).not.toContain(token)
      expect((await service.list(ben)).items).toHaveLength(1)
      await expect(service.prepare(ben, use(id))).rejects.toMatchObject({ status: 409 })
      await expect(service.prepare(ana, { ...use(id), agent: 'codex' })).rejects.toMatchObject({ status: 409 })
      const a = hash(await service.issue(ana, 'box', use(id)))
      const b = hash(await service.issue(other, 'other', use(id)))
      expect(await service.resolve(a)).toMatchObject({ organizationId: org, credential: { token } })
      expect(await service.resolve(b)).toMatchObject({ organizationId: other.organizationId, credential: { token } })
      expect(await service.get(ben, 'box')).toEqual({
        label: 'Workspace owner',
        scope: 'personal',
        switched: false,
        status: 'active',
      })
      await expect(service.remove(ben, id, true)).rejects.toMatchObject({ status: 404 })
      await service.remove(other, id, true)
      expect(await service.resolve(a)).toBeUndefined()
      expect(await service.resolve(b)).toBeUndefined()
      expect(await db.query('SELECT 1 FROM agent_key_grant')).toHaveLength(0)
    })

    it('requires a signed-in owner to share, blocks policy violations and never silently reactivates a grant', async () => {
      await expect(service.saveClaude(ben, team, token)).rejects.toMatchObject({ status: 403 })
      await expect(
        service.saveClaude({ ...ana, apiKey: {} } as OrganizationAuthContext, team, token),
      ).rejects.toMatchObject({ status: 403 })
      expect(provider.keyModels).not.toHaveBeenCalled()
      const { id } = await service.saveClaude(ana, team, token)
      const account = (await service.list(ben)).items[0]
      expect(account).toMatchObject({ scope: 'organization', models: { claude: [model] } })
      expect(account).not.toHaveProperty('expires_at')
      const grant = hash(await service.issue(ben, 'box', use(id)))
      expect(await service.resolve(grant)).toMatchObject({ userId: 'ben' })
      await expect(service.setClaudePolicy(ben, { personal_only: true })).rejects.toMatchObject({ status: 403 })
      await service.setClaudePolicy(ana, { personal_only: true })
      expect(await service.resolve(grant)).toBeUndefined()
      expect((await service.list(ana)).items[0].models).toEqual({})
      await expect(service.prepare(ben, use(id))).rejects.toMatchObject({ status: 409 })
      await service.setClaudePolicy(ana, { personal_only: false })
      expect(await service.resolve(grant)).toBeUndefined()
    })

    it('orders only complete, owned scopes and applies the fallback policy to running chats', async () => {
      const x = await service.saveClaude(ana, { ...personal, label: 'A' }, token)
      const y = await service.saveClaude(ana, { ...personal, label: 'B' }, token + '-b')
      const z = await service.saveClaude(ana, team, token + '-team')
      await expect(service.orderClaude(ana, [x.id])).rejects.toMatchObject({ status: 409 })
      await expect(service.orderClaude(ana, [x.id, x.id])).rejects.toMatchObject({ status: 409 })
      await expect(service.orderClaude(ana, [z.id, y.id])).rejects.toMatchObject({ status: 409 })
      await expect(service.orderClaude(ben, [z.id])).rejects.toMatchObject({ status: 403 })
      await expect(service.orderClaude(ben, [x.id])).rejects.toMatchObject({ status: 404 })
      await service.orderClaude(ana, [y.id, x.id])
      expect((await service.list(ana)).items.slice(0, 3)).toMatchObject([{ id: y.id }, { id: x.id }, { id: z.id }])
      const launch = { ...use(y.id), fallback_ids: [x.id] }
      const key = hash(await service.issue(ana, 'box', launch))
      await expect(service.setClaudePolicy(ben, { automatic_fallback: false })).rejects.toMatchObject({ status: 403 })
      await service.setClaudePolicy(ana, { automatic_fallback: false })
      expect(await service.list(ana)).toMatchObject({ claude_automatic_fallback: false, claude_personal_only: false })
      await expect(service.prepare(ana, launch)).rejects.toMatchObject({ status: 409 })
      expect(await activeGrant(key)).toMatchObject({ id: y.id, automaticFallback: false })
      await service.setClaudePolicy(ana, { personal_only: true })
      expect(await service.list(ana)).toMatchObject({ claude_automatic_fallback: false, claude_personal_only: true })
    })

    it('retains account limits across Boxes and honors a disabled fallback on an existing grant', async () => {
      const first = await service.saveClaude(ana, personal, token)
      const second = await service.saveClaude(ana, team, token + '-team')
      const launch = { ...use(first.id), fallback_ids: [second.id] }
      const a = hash(await service.issue(ana, 'box', launch))
      await db.query(`INSERT INTO box(id,"organizationId") VALUES ('second',$1)`, [org])
      const b = hash(await service.issue(ana, 'second', launch))
      const late = await activeGrant(b)
      const reset_at = new Date(Date.now() + 60000).toISOString()
      await service.report(
        await activeGrant(a),
        'quota',
        { reset_at, five_hour: { utilization: 1, reset_at } },
        'five_hour',
      )
      await service.report(late, 'active', { five_hour: { utilization: 0 } })
      expect(await service.get(ana, 'second')).toMatchObject({
        limited_until: reset_at,
        usage_at: expect.any(String),
        usage: { five_hour: { utilization: 1 } },
      })
      await service.setClaudePolicy(ana, { automatic_fallback: false })
      expect(await service.recoverClaude(await activeGrant(b))).toMatchObject({
        id: first.id,
        automaticFallback: false,
      })
      await service.setClaudePolicy(ana, { automatic_fallback: true })
      expect(await service.recoverClaude(await activeGrant(a))).toMatchObject({ id: second.id })
      await db.query("UPDATE agent_key SET usage_at=now()-interval '61 minutes' WHERE id=$1", [first.id])
      expect(await service.get(ana, 'second')).not.toHaveProperty('usage')
      expect(await service.get(ana, 'second')).toMatchObject({ limited_until: reset_at })
    })

    it('keeps existing chats only with explicit authorization and discards stale reports', async () => {
      const { id } = await service.saveClaude(ana, personal, token)
      const key = hash(await service.issue(ana, 'box', use(id)))
      const original = await activeGrant(key)
      const renewal = { ...personal, id, keep_chats: true }
      await expect(service.saveClaude(ben, renewal, token)).rejects.toMatchObject({ status: 404 })
      await service.saveClaude(ana, renewal, token + '-renewed')
      await service.report(original, 'expired')
      expect(await service.resolve(key)).toMatchObject({ credential: { token: token + '-renewed' } })
      expect(await service.get(ana, 'box')).toMatchObject({ status: 'active' })
      await service.saveClaude(ana, { ...personal, id }, token)
      expect(await service.resolve(key)).toBeUndefined()
    })

    it('denies expired, disabled and replaced credentials and keeps explicit renewal in scope', async () => {
      const { id } = await service.saveClaude(ana, personal, token)
      const key = hash(await service.issue(ana, 'box', use(id)))
      await db.query('UPDATE agent_key SET expires_at=now() WHERE id=$1', [id])
      expect(await service.resolve(key)).toBeUndefined()
      await expect(service.prepare(ana, use(id))).rejects.toMatchObject({ status: 409 })
      await expect(service.saveClaude(ana, { ...team, id }, token)).rejects.toMatchObject({ status: 404 })
      await service.saveClaude(ana, { ...personal, id }, session)
      expect(await service.resolve(key)).toBeUndefined()
      values['agentAccounts.types'] = []
      await expect(service.prepare(ana, use(id))).rejects.toMatchObject({ status: 409 })
    })

    it('rotates an expiring connection once across replicas without replacing its grants or resetting its usage', async () => {
      const second = new AgentKeysService(db, config, api)
      const { id } = await service.saveClaude(ana, personal, { ...session, expiresAt: Date.now() - 1 })
      const key = hash(await service.issue(ana, 'box', use(id)))
      const rotated = { ...session, key: token + '-new', refresh: randomBytes(32).toString('hex') }
      const renew = jest.spyOn(claude, 'renewClaude').mockResolvedValue(rotated)
      const [a, b] = await Promise.all([service.resolve(key), second.resolve(key)])
      expect(renew).toHaveBeenCalledTimes(1)
      expect(a).toMatchObject({ credential: { token: rotated.key }, generation: 0 })
      expect(b).toEqual(a)
      if (!a || !b) throw new Error('Both replicas must authorize this grant')
      const reading = { five_hour: { utilization: 0.08 } }
      await service.report(a, 'active', reading)
      const newer = { ...rotated, key: token + '-latest' }
      renew.mockResolvedValue(newer)
      await Promise.all([service.renewGrant(a, rotated.key), second.renewGrant(b, rotated.key)])
      expect(renew).toHaveBeenCalledTimes(2)
      expect(renew).toHaveBeenLastCalledWith(rotated)
      expect(await service.resolve(key)).toMatchObject({
        credential: { token: newer.key },
        generation: 0,
        connection: a.connection,
      })
      expect(await service.get(ana, 'box')).toMatchObject({ usage: reading })
      expect(JSON.stringify(await service.list(ana))).not.toContain(rotated.refresh)
      expect((await db.query('SELECT credential FROM agent_key WHERE id=$1', [id]))[0].credential).not.toContain(
        rotated.refresh,
      )
    })

    it('keeps a transient refresh failure retryable and rejects an invalid refresh grant across Boxes', async () => {
      const { id } = await service.saveClaude(ana, team, { ...session, expiresAt: 1 })
      const key = hash(await service.issue(ana, 'box', use(id)))
      const renew = jest
        .spyOn(claude, 'renewClaude')
        .mockRejectedValueOnce(new Error('throttle'))
        .mockRejectedValue(new CredentialRefused('invalid_grant'))
      await expect(service.resolve(key)).rejects.toMatchObject({ status: 503 })
      expect(await service.resolve(key)).toBeUndefined()
      expect(await service.resolve(key)).toBeUndefined()
      expect(renew).toHaveBeenCalledTimes(2)
      expect(await service.get(ana, 'box')).toMatchObject({ status: 'expired' })
    })

    it('claims one five-minute read across replicas and rate-limits owner refresh, retaining a failed reading for one hour', async () => {
      const { id } = await service.saveClaude(ana, team, session)
      const second = new AgentKeysService(db, config, api)
      const reading = { five_hour: { utilization: 0.01 }, seven_day: { utilization: 0.99 } }
      const usage = jest.spyOn(claude, 'claudeUsage').mockResolvedValue(reading)
      await Promise.all([service.pollUsage(), second.pollUsage()])
      await expect(service.refreshUsage(ben, id)).rejects.toMatchObject({ status: 403 })
      await service.refreshUsage(ana, id)
      expect(usage).toHaveBeenCalledTimes(1)
      expect(usage).toHaveBeenCalledWith(session.key)
      const age = (minutes: number) =>
        db.query(
          'UPDATE agent_key SET usage_checked_at=now()-make_interval(mins=>$1),usage_at=now()-make_interval(mins=>$1) WHERE id=$2',
          [minutes, id],
        )
      await age(3)
      await service.pollUsage()
      expect(usage).toHaveBeenCalledTimes(1)
      await Promise.all([service.refreshUsage(ana, id), second.refreshUsage(ana, id)])
      expect(usage).toHaveBeenCalledTimes(2)
      await age(5)
      usage.mockRejectedValue(new Error('rate limit'))
      await service.pollUsage()
      expect(usage).toHaveBeenCalledTimes(3)
      expect((await savedKeys())[0]).toMatchObject({ usage: reading, usage_at: expect.any(String) })
      await age(61)
      expect((await savedKeys())[0]).not.toHaveProperty('usage')
    })

    it('uses a fresh profile to release only the matching hold and ignores a poll overtaken by exhaustion', async () => {
      const { id } = await service.saveClaude(ana, personal, session)
      const key = hash(await service.issue(ana, 'box', use(id)))
      const grant = await activeGrant(key)
      const reading = { five_hour: { utilization: 0.4 } }
      const usage = jest
        .spyOn(claude, 'claudeUsage')
        .mockImplementationOnce(async () => {
          await service.report(grant, 'quota', { reset_at: new Date(Date.now() + 200_000).toISOString() }, 'five_hour')
          return reading
        })
        .mockResolvedValue(reading)
      await service.pollUsage()
      expect((await activeGrant(key)).limitedUntil).toBeDefined()
      await db.query("UPDATE agent_key SET usage_checked_at=now()-interval '5 minutes' WHERE id=$1", [id])
      await service.pollUsage()
      expect(usage).toHaveBeenCalledTimes(2)
      expect((await activeGrant(key)).limitedUntil).toBeUndefined()
    })
  })

  it('accepts a named key over HTTP, rejects invalid changes, and never returns the secret', async () => {
    await withKeyApi(async (url, as) => {
      const save = (data: object) =>
        fetch(url, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(data) })
      process.env.AGENTS_CONSOLE_ENABLED = 'false'
      expect((await save(shared)).status).toBe(404)
      process.env.AGENTS_CONSOLE_ENABLED = 'true'
      for (const invalid of [
        { label: '  ' },
        { label: 'a'.repeat(81) },
        { key: 'bad\nheader' },
        { scope: 'admin' },
        { provider: 'chatgpt' },
        { allowed_models: [] },
        { allowed_models: ['unknown'] },
      ]) {
        const response = await save({ ...shared, ...invalid })
        expect(response.status).toBe(400)
        expect(await response.text()).not.toContain(shared.key)
      }
      const saved = await save(shared)
      expect(saved.status).toBe(201)
      const body = await saved.json()
      expect(body).toEqual({ id: expect.any(String) })
      const keyUrl = `${url}/${body.id}`
      expect((await fetch(keyUrl + '/test', { method: 'POST' })).status).toBe(204)
      await issue(body.id)
      expect(await (await fetch(url + '/boxes/box')).json()).toEqual({
        label: 'team',
        scope: 'organization',
        switched: false,
        status: 'active',
      })
      as({ ...ana, apiKey: {} as never })
      expect((await fetch(url + '/boxes/box')).status).toBe(403)
      as(ben)
      expect((await fetch(keyUrl, { method: 'DELETE' })).status).toBe(403)
      as(ana)
      expect((await fetch(keyUrl, { method: 'DELETE' })).status).toBe(204)
      expect(await service.get(ana, 'box')).toBeNull()
    })
  })

  const payerApi = (url: string) => {
    const box = url + '/boxes/box'
    return {
      read: async () => (await fetch(box)).json(),
      confirm: async (revision: string, extra = {}) =>
        (
          await fetch(box + '/switch', {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ revision, ...extra }),
          })
        ).status,
    }
  }

  it('limits a payer switch to one launcher confirmation of the previewed quota report', async () => {
    const first = await add('first')
    const second = (await service.create(ana, shared)).id
    const last = await add('last')
    const key = await issue(first, second, last)
    const grant = await activeGrant(key)
    await withKeyApi(async (url, as) => {
      const { read, confirm } = payerApi(url)
      expect((await read()).next).toBeUndefined()
      await service.report(grant, 'quota', { remaining: 0 })
      const { next } = await read()
      expect(next).toEqual({ label: 'team', scope: 'organization', revision: expect.stringMatching(/^[a-f0-9]{64}$/) })
      expect(next.revision).not.toBe(key)
      expect(await confirm('invalid')).toBe(400)
      expect(await confirm(next.revision, { id: last })).toBe(400)
      as({ ...ana, apiKey: {} as never })
      expect(await confirm(next.revision)).toBe(403)
      as(ben)
      expect(await confirm(next.revision)).toBe(409)
      as({ ...ana, organizationId: randomUUID() })
      expect(await confirm(next.revision)).toBe(409)
      as(ana)
      process.env.AGENTS_CONSOLE_ENABLED = 'false'
      expect(await confirm(next.revision)).toBe(404)
      process.env.AGENTS_CONSOLE_ENABLED = 'true'
      const retry = await activeGrant(key)
      await service.report(retry, 'active')
      expect(await confirm(next.revision)).toBe(409)
      await service.report(retry, 'quota', { remaining: 0 })
      expect(await confirm(next.revision)).toBe(409)
      const { revision } = (await read()).next
      expect((await Promise.all([confirm(revision), confirm(revision)])).sort()).toEqual([204, 409])
      expect(await read()).toEqual({ label: 'team', scope: 'organization', switched: true, status: 'active' })
      const winner = await activeGrant(key)
      await service.report(winner, 'quota')
      expect(await confirm(revision)).toBe(409)
      expect((await activeGrant(key)).id).toBe(second)
      const pending = (await read()).next
      expect(await service.advance(winner)).toMatchObject({ id: last })
      expect(await confirm(pending.revision)).toBe(409)
      await service.report(await activeGrant(key), 'quota')
      expect((await read()).next).toBeUndefined()
    })
  })

  it('rechecks eligibility and connection identity at payer switch time', async () => {
    const first = await add('first')
    const second = await add('second')
    const key = await issue(first, second)
    await service.report(await activeGrant(key), 'quota')
    await withKeyApi(async (url) => {
      const { read, confirm } = payerApi(url)
      const { next } = await read()
      expect(next).toMatchObject({ label: 'second', scope: 'personal' })
      await db.query("UPDATE box SET state='stopped'")
      expect((await read()).next).toBeUndefined()
      expect(await confirm(next.revision)).toBe(409)
      await db.query("UPDATE box SET state='started'")
      await db.query(`UPDATE organization_user SET role='member' WHERE "userId"='ana'`)
      try {
        expect((await read()).next).toBeUndefined()
        expect(await confirm(next.revision)).toBe(409)
      } finally {
        await db.query(`UPDATE organization_user SET role='owner' WHERE "userId"='ana'`)
      }
      await db.query("UPDATE agent_key SET models=ARRAY['gpt-5'] WHERE id=$1", [first])
      expect((await read()).next).toBeUndefined()
      expect(await confirm(next.revision)).toBe(409)
      await db.query("UPDATE agent_key SET models=ARRAY['gpt-6'] WHERE id=$1", [first])
      await db.query('UPDATE agent_key SET expired=true WHERE id=$1', [second])
      expect((await read()).next).toBeUndefined()
      expect(await confirm(next.revision)).toBe(409)
      await service.create(ana, { ...input('second'), id: second, key: 'replacement' })
      expect(await confirm(next.revision)).toBe(409)
      expect((await activeGrant(key)).id).toBe(first)
      const fresh = (await read()).next
      await service.remove(ana, second)
      expect(await confirm(fresh.revision)).toBe(409)
      expect(await service.resolve(key)).toBeUndefined()
    })
  })

  const blockedBy = async (pid: number) => {
    const deadline = Date.now() + 2000
    while (Date.now() < deadline) {
      const [row] = await db.query('SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))', [pid])
      if (row) return row.pid
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
    throw new Error('Expected a database client waiting on the locked row')
  }

  async function confirmWhileBlocked(lockQuery: string, changeKey: () => Promise<unknown>) {
    await withKeyApi(async (url) => {
      const { read, confirm } = payerApi(url)
      const { next } = await read()
      const lock = db.createQueryRunner()
      await lock.startTransaction()
      let click: Promise<number> | undefined
      let write: Promise<unknown> | undefined
      try {
        const [{ pid }] = await lock.query(lockQuery)
        write = changeKey()
        const writer = await blockedBy(pid)
        click = confirm(next.revision)
        await blockedBy(writer)
      } finally {
        await lock.rollbackTransaction()
        await lock.release()
        await write
      }
      expect(await click).toBe(409)
    })
  }

  it('can reconnect the current key as default during a payer switch', async () => {
    const first = await add('first')
    const second = (await service.create(ana, { ...input('second'), is_default: true })).id
    const key = await issue(first, second)
    await service.report(await activeGrant(key), 'quota')
    // Pause the default change after clearing the old default, before replacing the current key.
    await db.query(`INSERT INTO box(id,"organizationId") VALUES ('pause',$1)`, [org])
    await db.query(`CREATE FUNCTION pause_default() RETURNS trigger AS $$
      BEGIN
        PERFORM 1 FROM box WHERE id='pause' FOR UPDATE;
        RETURN NEW;
      END;
      $$ LANGUAGE plpgsql;
      CREATE TRIGGER pause_default AFTER UPDATE OF is_default ON agent_key
        FOR EACH ROW WHEN (OLD.is_default AND NOT NEW.is_default) EXECUTE FUNCTION pause_default()`)
    try {
      await confirmWhileBlocked("SELECT pg_backend_pid() AS pid FROM box WHERE id='pause' FOR UPDATE", () =>
        service.create(ana, { ...input('first'), id: first, is_default: true, key: 'replacement' }),
      )
      expect((await activeGrant(key)).credential.token).toBe('replacement')
      expect((await savedKeys()).find((item) => item.is_default)?.id).toBe(first)
    } finally {
      await db.query('DROP FUNCTION pause_default() CASCADE')
    }
  })

  it.each(['reconnect', 'remove'])('rejects a payer switch racing a %s of the next key', async (change) => {
    const first = await add('first')
    const second = await add('second')
    const key = await issue(first, second)
    await service.report(await activeGrant(key), 'quota')
    // Hold a second Box's grant so the real key operation pauses with the candidate locked.
    await db.query(`INSERT INTO box(id,"organizationId") VALUES ('other',$1)`, [org])
    await service.issue(ana, 'other', plan(second))
    await confirmWhileBlocked(
      "SELECT pg_backend_pid() AS pid FROM agent_key_grant WHERE box_id='other' FOR UPDATE",
      () =>
        change === 'remove'
          ? service.remove(ana, second)
          : service.create(ana, { ...input('second'), id: second, key: 'replacement' }),
    )
    expect((await service.resolve(key))?.id).toBe(change === 'remove' ? undefined : first)
  })

  it('leaves legacy connections intact and seals every named credential separately through rotation', async () => {
    const first = await add('first'),
      second = await add('second')
    const key = await issue(first)
    expect(JSON.stringify(await db.query('SELECT * FROM agent_key'))).not.toContain('test-first')
    const previous = values['agentAccounts.encryptionKeys']
    const next = randomBytes(32).toString('base64')
    try {
      values['agentAccounts.encryptionKeys'] = `${next},${previous}`
      await service.reseal()
      values['agentAccounts.encryptionKeys'] = next
      expect((await service.resolve(key))?.credential.token).toBe('test-first')
      await db.query('UPDATE agent_key SET credential=(SELECT credential FROM agent_key WHERE id=$1) WHERE id=$2', [
        second,
        first,
      ])
      expect(await service.resolve(key)).toBeUndefined()
    } finally {
      values['agentAccounts.encryptionKeys'] = previous
    }
    expect((await new AgentAccountsService(db, config, api).credential(ana, 'openai')).token).toBe(
      'personal-before-migration',
    )
  })

  it('lets only a signed-in owner manage shared keys and filters their models before a Box starts', async () => {
    await expect(service.create(ben, shared)).rejects.toMatchObject({ status: 403 })
    await expect(service.create({ ...ana, apiKey: {} as never }, shared)).rejects.toMatchObject({ status: 403 })
    const { id } = await service.create(ana, shared)
    const privateId = await add('private')
    const list = await service.list(ben)
    expect(list.items).toMatchObject([{ id, scope: 'organization', models: { codex: ['gpt-6'] } }])
    expect(JSON.stringify(list)).not.toContain('test-team')
    await expect(service.remove(ben, id)).rejects.toMatchObject({ status: 403 })
    await expect(service.test(ben, privateId)).rejects.toMatchObject({ status: 404 })
    await expect(service.prepare(ben, plan(privateId))).rejects.toMatchObject({ status: 409 })
    await expect(service.prepare(ben, { ...plan(id), model: 'gpt-5' })).rejects.toMatchObject({ status: 409 })
    const key = hash(await service.issue(ben, 'box', plan(id)))
    expect((await service.resolve(key))?.userId).toBe('ben')
    expect(await service.get(ana, 'box')).toBeNull()
    await db.query(`UPDATE organization_role SET permissions='{}'`)
    expect(await service.resolve(key)).toBeUndefined()
    await db.query(`UPDATE organization_role SET permissions=ARRAY['write:boxes']`)
  })

  it('advances a confirmed quota step once across instances, and honors revocation of any step', async () => {
    const first = await add('first'),
      second = await add('second'),
      last = await add('last')
    const key = await issue(first, second, last)
    const grant = await activeGrant(key)
    expect(await service.advance(grant)).toBeUndefined()
    const other = new AgentKeysService(db, config, api)
    await service.report(grant, 'quota', { remaining: 0, reset_at: '2030-01-01T00:00:00Z' })
    expect(await other.get(ana, 'box')).toMatchObject({
      label: 'first',
      status: 'quota',
      usage: { remaining: 0 },
      reset_at: '2030-01-01T00:00:00Z',
    })
    const [a, b] = await Promise.all([service.advance(grant), other.advance(grant)])
    expect(a).toMatchObject({ index: 1, id: second, credential: { token: 'test-second' } })
    expect(b).toEqual(a)
    await service.report(grant, 'expired')
    expect(await other.get(ana, 'box')).toMatchObject({ label: 'second', switched: true, status: 'active' })
    if (!a) throw new Error('Expected the second payer')
    await service.report(a, 'quota')
    expect(await other.advance(a)).toMatchObject({ index: 2, id: last })
    expect(await service.advance(grant)).toBeUndefined()
    await service.remove(ana, first)
    expect(await other.resolve(key)).toBeUndefined()
    expect(await service.advance(a)).toBeUndefined()
  })

  it('keeps one default per provider and scope, and stops on an exhausted list or an authentication failure', async () => {
    const { id } = await service.create(ana, { ...input('one'), is_default: true })
    await service.create(ana, { ...input('two'), is_default: true })
    await service.create(ana, { ...shared, is_default: true })
    expect((await savedKeys()).filter((item) => item.is_default).map((item) => item.label)).toEqual(['two', 'team'])
    const key = await issue(id)
    const grant = await activeGrant(key)
    await service.report(grant, 'quota')
    expect(await service.advance(grant)).toBeUndefined()
    await service.report(grant, 'expired')
    expect(await service.resolve(key)).toBeUndefined()
    await service.create(ana, { ...input('one'), id, key: 'new-value' })
    expect((await service.resolve(key))?.credential.token).toBe('new-value')
    jest.spyOn(api, 'models').mockRejectedValueOnce(new CredentialRefused('invalid'))
    await expect(service.test(ana, id)).rejects.toMatchObject({ status: 400 })
    expect(await service.resolve(key)).toBeUndefined()
    await service.test(ana, id)
    expect((await service.resolve(key))?.credential.token).toBe('new-value')
  })

  it('requires a distinct key on the same endpoint and refuses plan rotation', async () => {
    const listing = jest.spyOn(provider, 'keyModels').mockResolvedValue(['gpt-6'])
    const custom = (name: string, address: string, format = 'chat') =>
      service.create(ana, { ...input(name), provider: 'openai-compatible', fields: { address, format } })
    const { id } = await custom('first', 'https://one.example/v1')
    listing.mockClear()
    await expect(
      service.create(ana, {
        ...input('first'),
        provider: 'openai-compatible',
        id,
        fields: { address: 'https://different.example/v1', format: 'chat' },
      }),
    ).rejects.toMatchObject({ status: 409 })
    expect(listing).not.toHaveBeenCalled()
    const other = await custom('second', 'https://two.example/v1')
    const wire = await custom('third', 'https://one.example/v1', 'responses')
    const selected = {
      ...plan(id),
      agent: 'opencode',
      account: 'openai-compatible' as const,
      model: 'openai-compatible/gpt-6',
    }
    await expect(service.prepare(ana, selected)).resolves.toMatchObject({ token: 'test-first' })
    for (const fallback of [id, other.id, wire.id])
      await expect(service.prepare(ana, { ...selected, fallback_ids: [fallback] })).rejects.toMatchObject({
        status: 409,
      })
    const go = await service.create(ben, { ...input('go'), provider: 'opencode-go' })
    const picked = { ...plan(go.id), agent: 'opencode', account: 'opencode-go' as const, model: 'opencode-go/gpt-6' }
    await expect(service.prepare(ben, picked)).resolves.toMatchObject({ token: 'test-go' })
    await expect(service.prepare(ben, { ...picked, fallback_ids: [id] })).rejects.toMatchObject({ status: 409 })
  })

  it('keeps OpenCode Go personal even for the owner of a team', async () => {
    const listing = jest.spyOn(provider, 'keyModels').mockResolvedValue(['gpt-6'])
    listing.mockClear()
    await expect(service.create(ana, { ...shared, provider: 'opencode-go' })).rejects.toMatchObject({ status: 400 })
    expect(listing).not.toHaveBeenCalled()
    const { id } = await service.create(ana, { ...input('mine'), provider: 'opencode-go' })
    const selected = { ...plan(id), agent: 'opencode', account: 'opencode-go' as const, model: 'opencode-go/gpt-6' }
    const key = hash(await service.issue(ana, 'box', selected))
    expect((await service.resolve(key))?.userId).toBe('ana')
    const { items } = await service.list(ana)
    expect(items).toMatchObject([{ id, scope: 'personal' }])
    expect(items[0]).toHaveProperty('fallback_ids_by_model', {})
    expect((await service.list(ben)).items).toEqual([])
  })

  it('does not list, start or spend a previously saved organization OpenCode Go key', async () => {
    jest.spyOn(provider, 'keyModels').mockResolvedValue(['gpt-6'])
    const { id } = await service.create(ana, { ...input('old'), provider: 'opencode-go' })
    const selected = { ...plan(id), agent: 'opencode', account: 'opencode-go' as const, model: 'opencode-go/gpt-6' }
    const key = hash(await service.issue(ana, 'box', selected))
    // Simulate a stored organization key with a valid binding and an already running grant.
    const seal = new SealingKeys(String(values['agentAccounts.encryptionKeys']), 'AGENT_ACCOUNT_ENCRYPTION_KEYS')
    const sealed = seal.seal(
      JSON.stringify({ key: 'test-old' }),
      JSON.stringify(['agent_key', org, null, 'opencode-go', id]),
    )
    await db.query('UPDATE agent_key SET user_id=NULL,credential=$2 WHERE id=$1', [id, sealed])
    expect(await service.resolve(key)).toBeUndefined()
    expect(await service.get(ana, 'box')).toBeNull()
    expect((await service.list(ben)).items).toEqual([])
    await expect(service.prepare(ana, selected)).rejects.toMatchObject({ status: 409 })
    await db.query('DELETE FROM agent_key_grant')
    await expect(service.issue(ben, 'box', selected)).rejects.toMatchObject({ status: 409 })
  })

  it('lists only visible matching fallback keys, treating omitted format as chat', async () => {
    jest.spyOn(provider, 'keyModels').mockResolvedValue(['gpt-6', 'gpt-5'])
    const endpoint = 'https://one.example/v1'
    const base = {
      ...input('primary'),
      provider: 'openai-compatible',
      fields: { address: endpoint },
      allowed_models: ['gpt-6'],
    }
    const { id } = await service.create(ana, base)
    const peer = await service.create(ana, {
      ...base,
      ...shared,
      provider: base.provider,
      fields: { address: endpoint, format: 'chat' },
    })
    await service.create(ben, { ...base, label: 'invisible' })
    await service.create(ana, { ...base, label: 'different server', fields: { address: 'https://two.example/v1' } })
    await service.create(ana, {
      ...base,
      label: 'different format',
      fields: { address: endpoint, format: 'responses' },
    })
    await service.create(ana, { ...base, label: 'different model', allowed_models: ['gpt-5'] })
    const expired = await service.create(ana, { ...base, label: 'expired' })
    await db.query('UPDATE agent_key SET expired=true WHERE id=$1', [expired.id])
    await add('another provider')
    const list = await service.list(ana)
    const saved = list.items.filter((item) => 'id' in item)
    const alternatives = (keyId: string) => saved.find((key) => key.id === keyId)?.fallback_ids_by_model
    expect(alternatives(id)).toEqual({ 'opencode/openai-compatible/gpt-6': [peer.id] })
    expect(alternatives(peer.id)).toEqual({ 'opencode/openai-compatible/gpt-6': [id] })
    expect(alternatives(expired.id)).toEqual({})
    expect(JSON.stringify(list)).not.toContain(endpoint)
    await expect(
      service.prepare(ana, {
        ...plan(id, peer.id),
        agent: 'opencode',
        account: 'openai-compatible',
        model: 'openai-compatible/gpt-6',
      }),
    ).resolves.toMatchObject({ token: base.key })
  })

  it('matches picker and launch eligibility for each Foundry deployment on the same keys', async () => {
    jest.spyOn(provider, 'keyModels').mockResolvedValue(['same', 'mixed'])
    const foundry = (name: string, fields: Record<string, string>) =>
      service.create(ana, {
        ...input(name),
        provider: 'foundry',
        fields: { resource: 'one', ...fields },
      })
    const first = await foundry('first', { deployments: 'same,mixed' })
    const opposite = await foundry('second', { deployments: 'same', claude: 'mixed' })
    const matching = await foundry('third', { deployments: 'mixed,same' })
    const saved = await savedKeys()
    const picked = {
      ...plan(first.id, opposite.id),
      agent: 'opencode',
      account: 'foundry' as const,
      model: 'foundry/mixed',
    }
    await expect(service.prepare(ana, picked)).rejects.toMatchObject({ status: 409 })
    await expect(service.prepare(ana, { ...picked, fallback_ids: [matching.id] })).resolves.toMatchObject({
      token: 'test-first',
    })
    await expect(service.prepare(ana, { ...picked, model: 'foundry/same' })).resolves.toMatchObject({
      token: 'test-first',
    })
    const alternatives = (id: string) => saved.find((key) => key.id === id)?.fallback_ids_by_model
    expect(alternatives(first.id)?.['opencode/foundry/same']).toEqual([opposite.id, matching.id])
    expect(alternatives(first.id)?.['opencode/foundry/mixed']).toEqual([matching.id])
    expect(alternatives(opposite.id)?.['opencode/foundry/same']).toEqual([first.id, matching.id])
    expect(alternatives(opposite.id)?.['opencode/foundry/mixed']).toBeUndefined()
  })

  it('ignores late quota or rejection reports after a credential is replaced', async () => {
    const id = await add('one')
    const key = await issue(id, await add('two'))
    const stale = await activeGrant(key)
    await service.create(ana, { ...input('one'), id, key: 'new-value' })
    await service.report(stale, 'quota')
    expect(await service.advance(stale)).toBeUndefined()
    await service.report(stale, 'expired')
    expect((await service.resolve(key))?.credential.token).toBe('new-value')
  })

  it('accepts a UUID in either case when replacing a key', async () => {
    const id = await add('one')
    await service.create(ana, { ...input('one'), id: id.toUpperCase(), key: 'updated' })
    expect((await service.prepare(ana, plan(id))).token).toBe('updated')
  })

  it('treats a null optional fallback list as off', async () => {
    const id = await add('one')
    const key = await service.issue(ana, 'box', { ...plan(id), fallback_ids: null })
    const grant = await activeGrant(hash(key))
    await service.report(grant, 'quota')
    expect(await service.advance(grant)).toBeUndefined()
  })

  it.each(['current', 'next'])('does not switch when the %s key expires after issuance', async (step) => {
    const first = await add('one')
    const second = await add('two')
    const grant = await activeGrant(await issue(first, second))
    await service.report(grant, 'quota')
    jest.spyOn(api, 'models').mockRejectedValueOnce(new CredentialRefused('invalid'))
    await expect(service.test(ana, step === 'current' ? first : second)).rejects.toMatchObject({ status: 400 })
    expect(await service.advance(grant)).toBeUndefined()
    expect(await service.get(ana, 'box')).toMatchObject({ label: 'one', switched: false })
  })

  it('removes the departing member’s personal keys and grants without deleting an organization key', async () => {
    const { id } = await service.create(ana, shared)
    const own = await service.create(ben, input('own'))
    const key = hash(await service.issue(ben, 'box', plan(id, own.id)))
    await db.query(`DELETE FROM organization_user WHERE "userId"='ben'`)
    try {
      expect(await service.resolve(key)).toBeUndefined()
      expect(await db.query('SELECT id FROM agent_key')).toEqual([{ id }])
      expect(await db.query('SELECT 1 FROM agent_key_grant')).toEqual([])
    } finally {
      await db.query(`INSERT INTO organization_user VALUES ($1,'ben','member')`, [org])
    }
    expect(await service.resolve(key)).toBeUndefined()
  })

  describe('the models of a Box', () => {
    const codex = 'codex_1'
    const message = (model?: string) => ({ options: { model } })
    const opencode = 'ses_1'
    const models = () => new BoxModels(db, new AgentAccountsService(db, config, api), config)

    it('allows the agent of a named key its one model, by the name its program uses', async () => {
      await issue(await add('named'))
      for (const [agent, own, other] of [
        [codex, 'gpt-6', 'gpt-5'],
        [opencode, 'openai/gpt-6', 'openai/gpt-5'],
      ]) {
        expect(await models().offered('box', agent)).toEqual([own])
        await models().check('box', agent, message(own))
        await models().check('box', agent, message())
        await expect(models().check('box', agent, message(other))).rejects.toMatchObject({ status: 409 })
        await expect(models().check('box', agent)).rejects.toMatchObject({ status: 400 })
      }
    })

    it('offers the whole personal account that pays for the Box', async () => {
      const none = {} as never
      await new AgentModelService(db, none, none, none, none).issueKey(ana, 'box', 'openai')
      expect(await models().offered('box', codex)).toEqual(['gpt-6', 'gpt-5'])
      expect(await models().offered('box', opencode)).toEqual(['openai/gpt-6', 'openai/gpt-5'])
      await models().check('box', codex, message('gpt-5'))
      await models().check('box', codex)
    })

    it('leaves a Box alone that has no key of ours', async () => {
      expect(await models().offered('box', codex)).toBeUndefined()
      await models().check('box', codex, message('anything'))
      await models().check('box', codex)
    })
  })

  it('refuses rollback with a live grant and reopens saved credentials after a drained rollback', async () => {
    const first = await add('kept')
    await issue(first)
    const runner = db.createQueryRunner()
    try {
      await expect(migration.down(runner)).rejects.toThrow('Drain named agent key grants')
      await db.query('DELETE FROM agent_key_grant')
      await migration.down(runner)
      await migration.up(runner)
      expect((await service.prepare(ana, plan(first))).token).toBe('test-kept')
    } finally {
      await runner.release()
    }
  })
})
