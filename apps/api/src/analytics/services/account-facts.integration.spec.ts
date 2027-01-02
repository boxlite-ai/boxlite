/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { randomUUID } from 'node:crypto'
import { ConfigService } from '@nestjs/config'
import { ExecutionContextHost } from '@nestjs/core/helpers/execution-context-host'
import Redis from 'ioredis'
import { lastValueFrom, of } from 'rxjs'
import { DataSource } from 'typeorm'
import { readPostHogRequest } from '../../../test/posthog-request'
import { configuration } from '../../config/configuration'
import { TypedConfigService } from '../../config/typed-config.service'
import { ProductAnalyticsConsent1795420800000 } from '../../migrations/pre-deploy/1795420800000-product-analytics-consent-migration'
import { AddSignupClaim1795996800000 } from '../../migrations/pre-deploy/1795996800000-add-signup-claim-migration'
import { AddRecordingPreference1797800000000 } from '../../migrations/pre-deploy/1797800000000-add-recording-preference-migration'
import { RestrictLegacyGrants1797868800000 } from '../../migrations/pre-deploy/1797868800000-restrict-legacy-grants-migration'
import { CommerceInternalClient } from '../../commerce/commerce-internal.client'
import { recordOutcomes } from '../../common/utils/business-event.util'
import { MetricsInterceptor } from '../../interceptors/metrics.interceptor'
import {
  AccountFactsService,
  accountFactsKey,
  organizationFactsKey,
  organizationPlanKey,
} from './account-facts.service'
import { AnalyticsConsentService } from './analytics-consent.service'
import { AnalyticsService } from './analytics.service'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
const ana = 'github|ana'

databaseSuite('Account facts on delivered analytics events', () => {
  const schema = 'facts_' + randomUUID().replaceAll('-', '')
  const org = randomUUID()
  const options = {
    type: 'postgres' as const,
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database: process.env.DB_DATABASE,
  }
  let observer: DataSource
  let db: DataSource
  let redis: Redis
  let consent: AnalyticsConsentService
  let server: Server
  let analytics: AnalyticsService
  let billing: Server
  let commerce: CommerceInternalClient
  let commerceConfig: Record<string, string | undefined>
  /** What the billing server answers; undefined leaves the request hanging. */
  let plan: { status: number; body: unknown } | undefined
  let planRequests: string[]
  let reply: (uuid: string) => { status: number; body: unknown }
  let received: { event: string; uuid: string; distinct_id: string; properties: Record<string, unknown> }[]

  const accepted = () => ({ status: 200, body: { results: {} } })
  const facts = () => received.map(({ properties }) => properties.$set).filter(Boolean)
  const send = async (
    count = 1,
    event: Partial<Parameters<AnalyticsService['capture']>[0]> = {},
    organizations = [org],
  ) => {
    const before = received.length
    for (let i = 0; i < count; i++) {
      analytics.capture(
        { event: 'box.open', distinctId: ana, uuid: randomUUID(), ...event },
        { users: [ana], organizations },
      )
    }
    await Promise.all(analytics['pending'])
    return received.length - before
  }

  beforeAll(async () => {
    observer = await new DataSource(options).initialize()
    await observer.query(`CREATE SCHEMA "${schema}"`)
    db = await new DataSource({ ...options, extra: { max: 3, options: '-c search_path=' + schema } }).initialize()
    await db.query(`CREATE TABLE "user" (id varchar PRIMARY KEY, email varchar DEFAULT '', name varchar DEFAULT '',
      "emailVerified" boolean DEFAULT false, "createdAt" timestamptz DEFAULT now())`)
    await db.query(`CREATE TABLE organization (id uuid PRIMARY KEY, "createdBy" varchar, name varchar DEFAULT 'Acme',
      "createdAt" timestamptz DEFAULT '2026-01-01T00:00:00Z', onboarding jsonb)`)
    await db.query(`CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar,
      role varchar DEFAULT 'member', "isDefaultForUser" boolean DEFAULT false)`)
    const runner = db.createQueryRunner()
    try {
      await new ProductAnalyticsConsent1795420800000().up(runner)
      await new AddSignupClaim1795996800000().up(runner)
      await new AddRecordingPreference1797800000000().up(runner)
      await new RestrictLegacyGrants1797868800000().up(runner)
    } finally {
      await runner.release()
    }
    await db.query(`INSERT INTO "user" VALUES ($1, 'ana@example.test', 'Ana', true, '2026-01-02T03:04:05Z')`, [ana])
    await db.query(`INSERT INTO "user" (id) VALUES ('creator')`)
    await db.query(`INSERT INTO organization VALUES ($1, 'creator')`, [org])
    await db.query(`INSERT INTO organization_user VALUES ($1, $2, 'member'), ($3, $2, 'owner')`, [
      org,
      ana,
      randomUUID(),
    ])
    server = createServer(async (request, response) => {
      const { batch } = await readPostHogRequest(request)
      received.push(...batch)
      const { status, body } = reply(batch[0].uuid)
      response.writeHead(status, { 'Content-Type': 'application/json' }).end(JSON.stringify(body))
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    billing = createServer((request, response) => {
      planRequests.push(request.url ?? '')
      if (plan) response.writeHead(plan.status, { 'Content-Type': 'application/json' }).end(JSON.stringify(plan.body))
    })
    await new Promise<void>((resolve) => billing.listen(0, '127.0.0.1', resolve))
    redis = new Redis({
      host: process.env.REDIS_HOST ?? '127.0.0.1',
      port: Number(process.env.REDIS_PORT ?? 6379),
      keyPrefix: schema + ':',
      maxRetriesPerRequest: 0,
    })
    await new Promise<void>((resolve) => redis.once('ready', () => resolve()))
  })
  beforeEach(async () => {
    received = []
    reply = accepted
    planRequests = []
    plan = { status: 200, body: { plan: { planName: 'Starter', status: 'active' } } }
    commerceConfig = {}
    commerce = new CommerceInternalClient({ get: (key: string) => commerceConfig[key] } as TypedConfigService)
    await db.query('TRUNCATE product_analytics_consent')
    const keys = await redis.keys(schema + ':*')
    if (keys.length) await redis.del(keys.map((key) => key.slice(schema.length + 1)))
    consent = new AnalyticsConsentService(db, redis, new TypedConfigService(new ConfigService(configuration)))
    const config: Record<string, string> = {
      'posthog.apiKey': 'phc_test',
      'posthog.environment': 'test',
      'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
    }
    analytics = new AnalyticsService(
      { get: (key: string) => config[key] } as TypedConfigService,
      consent,
      new AccountFactsService(db, redis, consent, commerce),
    )
  })
  afterEach(async () => {
    jest.restoreAllMocks()
    await analytics.onApplicationShutdown()
  })
  afterAll(async () => {
    redis?.disconnect()
    await new Promise<void>((resolve) => server.close(() => resolve()))
    await new Promise<void>((resolve) => billing.close(() => resolve()))
    await db?.destroy()
    await observer.query(`DROP SCHEMA "${schema}" CASCADE`)
    await observer.destroy()
  })

  it('names a person whose browser never reached PostHog, on exactly one of several concurrent events', async () => {
    expect(await send(5)).toBe(5)
    expect(facts()).toEqual([
      {
        email: 'ana@example.test',
        name: 'Ana',
        email_verified: true,
        signed_up_at: '2026-01-02T03:04:05.000Z',
        sign_in_method: 'github',
        organization_count: 2,
        owns_organization: true,
      },
    ])
    await send()
    expect(facts()).toHaveLength(1)
    expect(await redis.ttl(accountFactsKey(ana))).toBeGreaterThan(86_000)
  })

  it.each([
    ['an HTTP failure', () => ({ status: 503, body: {} })],
    [
      'an event dropped inside a 2xx response',
      (uuid: string) => ({ status: 200, body: { results: { [uuid]: { result: 'drop', details: 'invalid' } } } }),
    ],
  ])('sends the facts again after %s', async (_name, failure) => {
    reply = failure
    await send()
    expect(facts()).toHaveLength(1)
    expect(await redis.exists(accountFactsKey(ana))).toBe(0)
    reply = accepted
    await send(2)
    expect(facts()).toHaveLength(2)
  })

  it('sends the event without facts when their read fails, then retries', async () => {
    const query = db.query.bind(db)
    jest.spyOn(db, 'query').mockImplementation((sql: string, ...rest: unknown[]) => {
      if (sql.includes('"emailVerified"')) throw new Error('read failed')
      return query(sql, ...(rest as []))
    })
    expect(await send()).toBe(1)
    expect(facts()).toHaveLength(0)
    jest.restoreAllMocks()
    await send()
    expect(facts()).toHaveLength(1)
  })

  it('sends the event without facts when the Redis claim fails', async () => {
    const set = redis.set.bind(redis) as (...args: unknown[]) => Promise<'OK'>
    jest
      .spyOn(redis, 'set')
      .mockImplementation(((key: string, ...rest: unknown[]) =>
        key === accountFactsKey(ana) ? Promise.reject(new Error('redis failed')) : set(key, ...rest)) as never)
    expect(await send()).toBe(1)
    expect(facts()).toHaveLength(0)
  })

  it.each([ana, 'creator'])('sends and claims nothing while %s has usage analytics off', async (user) => {
    await consent.setPreference(user, 'usage', false)
    expect(await send()).toBe(0)
    expect(await redis.exists(accountFactsKey(ana))).toBe(0)
  })

  const active = () => send(1, { event: 'org.active' })
  const organizationFacts = () =>
    received.filter(({ event }) => event === '$groupidentify').map(({ properties }) => properties.$group_set)

  const rename = async (name: string) => {
    const [[saved]] = await db.query('UPDATE organization SET name = $2 WHERE id = $1 RETURNING id, name', [org, name])
    const request = {
      method: 'PATCH',
      route: { path: '/api/organizations/:organizationId/name' },
      params: { organizationId: org },
      user: { userId: ana },
    }
    const metrics = new MetricsInterceptor(analytics)
    return lastValueFrom(metrics.intercept(new ExecutionContextHost([request, {}]), { handle: () => of(saved) }))
  }

  it('identifies the new default organization as soon as registration commits', async () => {
    const id = randomUUID()
    await recordOutcomes(
      { name: 'user.registration', correlationId: 'creator' },
      () =>
        db.transaction(async (manager) => {
          await manager.query('INSERT INTO organization VALUES ($1, $2, $3)', [id, 'creator', 'New workspace'])
          await manager.query('INSERT INTO organization_user VALUES ($1, $2, $3, true)', [id, 'creator', 'owner'])
          await Promise.all(analytics['pending'])
          expect(organizationFacts()).toHaveLength(0)
          return id
        }),
      () => 'registration_failed',
      (saved) => saved,
    )
    await Promise.all(analytics['pending'])
    expect(organizationFacts()).toEqual([
      {
        name: 'New workspace',
        created_at: '2026-01-01T00:00:00.000Z',
        is_default_for_creator: true,
        environment: 'test',
      },
    ])
    expect(received.find(({ event }) => event === '$groupidentify')?.properties.$group_key).toBe(id)
  })

  it('names an active organization once a day and picks up a rename in the next window', async () => {
    const facts = {
      name: 'Acme',
      created_at: '2026-01-01T00:00:00.000Z',
      is_default_for_creator: false,
      environment: 'test',
    }
    await Promise.all([active(), active(), active()])
    expect(organizationFacts()).toEqual([facts])
    expect(received.find(({ event }) => event === '$groupidentify')).toMatchObject({
      distinct_id: '$organization_' + org,
      properties: { $group_type: 'organization', $group_key: org },
    })
    expect(await redis.ttl(organizationFactsKey(org))).toBeGreaterThan(86_000)

    await db.query(`UPDATE organization SET name = 'Acme Labs' WHERE id = $1`, [org])
    await db.query(`INSERT INTO organization_user VALUES ($1, 'creator', 'owner', true)`, [org])
    await active()
    expect(organizationFacts()).toHaveLength(1)
    await redis.del(organizationFactsKey(org))
    await active()
    expect(organizationFacts()).toEqual([facts, { ...facts, name: 'Acme Labs', is_default_for_creator: true }])
  })

  it('sends a saved use case without its note, and omits the property when none is saved', async () => {
    await active()
    expect(organizationFacts()[0]).not.toHaveProperty('use_case')
    await redis.del(organizationFactsKey(org))
    const answer = { useCase: 'coding-agent', note: 'private-note', submittedBy: 'creator', submittedAt: 'now' }
    await db.query('UPDATE organization SET onboarding = $2 WHERE id = $1', [org, answer])
    try {
      await active()
      expect(organizationFacts()[1]).toMatchObject({ use_case: 'coding-agent' })
      expect(JSON.stringify(received)).not.toContain('private-note')
    } finally {
      await db.query('UPDATE organization SET onboarding = NULL WHERE id = $1', [org])
    }
  })

  it('sends nothing for an organization that no longer exists, and does not use up its window', async () => {
    const deleted = randomUUID()
    const deliver = jest.fn(async () => true)
    await new AccountFactsService(db, redis, consent, commerce).identifyOrganization(deleted, deliver)
    expect(deliver).not.toHaveBeenCalled()
    expect(await redis.exists(organizationFactsKey(deleted))).toBe(0)
  })

  it('names the organization again after PostHog refuses it', async () => {
    reply = () => ({ status: 503, body: {} })
    await active()
    expect(organizationFacts()).toHaveLength(1)
    reply = accepted
    await active()
    await active()
    expect(organizationFacts()).toHaveLength(2)
  })

  describe('with billing set up', () => {
    const plans = () => organizationFacts().filter((group) => group && 'plan' in (group as object))
    const names = () => organizationFacts().filter((group) => group && 'name' in (group as object))

    beforeEach(() => {
      const origin = 'http://127.0.0.1:' + (billing.address() as AddressInfo).port
      commerceConfig = {
        billingApiUrl: origin + '/api/billing',
        'usageExport.token': 'token',
        'usageExport.url': origin,
      }
    })

    it('refreshes every rename inside both daily windows and leaves those windows in place', async () => {
      await active()
      const windows = [organizationFactsKey(org), organizationPlanKey(org)]
      for (const key of windows) expect(await redis.expire(key, 60)).toBe(1)
      const original = names()[0] as object
      const answer = { useCase: 'coding-agent', note: 'private-note', submittedBy: ana }
      await db.query('UPDATE organization SET onboarding = $2 WHERE id = $1', [org, answer])
      try {
        for (const name of ['First edit', 'Second edit']) {
          await rename(name)
          await Promise.all(analytics['pending'])
          expect(names().at(-1)).toEqual({
            ...original,
            name,
            use_case: 'coding-agent',
          })
        }
        await active()
        expect(names()).toHaveLength(3)
        expect(plans()).toHaveLength(3)
        expect(planRequests).toEqual(Array(3).fill(`/api/billing/organization/${org}/plan`))
        for (const key of windows) {
          const ttl = await redis.ttl(key)
          expect(ttl).toBeGreaterThan(0)
          expect(ttl).toBeLessThanOrEqual(60)
        }
      } finally {
        await db.query('UPDATE organization SET onboarding = NULL WHERE id = $1', [org])
      }
    })

    it('drains an immediate refresh on shutdown even when Commerce fails', async () => {
      plan = { status: 503, body: {} }
      await rename('Last save')
      await analytics.onApplicationShutdown()
      expect(names()).toEqual([expect.objectContaining({ name: 'Last save' })])
      expect(planRequests).toHaveLength(1)
      expect(plans()).toHaveLength(0)
    })

    it('sends the plan of an active organization once a day', async () => {
      await Promise.all([active(), active()])
      await active()
      expect(plans()).toEqual([{ plan: 'Starter', plan_status: 'active', environment: 'test' }])
      expect(planRequests).toEqual([`/api/billing/organization/${org}/plan`])
      expect(await redis.ttl(organizationPlanKey(org))).toBeGreaterThan(86_000)
    })

    it.each([
      ['fails', { status: 503, body: {} }],
      ['never answers', undefined],
    ])('still sends the name when billing %s, and asks again on the next event', async (_, answer) => {
      plan = answer
      await active()
      expect(names()).toHaveLength(1)
      expect(plans()).toHaveLength(0)
      plan = { status: 200, body: {} }
      await active()
      expect(names()).toHaveLength(1)
      expect(plans()).toEqual([{ plan: 'none', plan_status: 'none', environment: 'test' }])
    })

    it.each([ana, 'creator'])('skips edits and activity while %s has usage analytics off', async (person) => {
      await consent.setPreference(person, 'usage', false)
      await rename('Private')
      await active()
      expect(planRequests).toEqual([])
      expect(received).toHaveLength(0)
      await consent.setPreference(person, 'usage', true)
      await active()
      expect(names()).toEqual([expect.objectContaining({ name: 'Private' })])
      expect(plans()).toHaveLength(1)
    })
  })

  it('names no organization on other events or while its creator has usage analytics off', async () => {
    await send()
    await consent.setPreference('creator', 'usage', false)
    await active()
    expect(organizationFacts()).toHaveLength(0)
    expect(await redis.exists(organizationFactsKey(org))).toBe(0)
  })

  it('adds no facts to events that are not about a person', async () => {
    await send(1, { distinctId: 'runner:1' })
    await send(1, { options: { process_person_profile: false } })
    expect(received).toHaveLength(2)
    expect(facts()).toHaveLength(0)
  })

  it('leaves a login, which belongs to no organization, to the member choice alone', async () => {
    const login = () => send(1, { event: 'user.login', groups: undefined }, [])
    await consent.setPreference(ana, 'usage', false)
    expect(await login()).toBe(0)
    expect(await redis.exists(accountFactsKey(ana))).toBe(0)
    await consent.setPreference(ana, 'usage', true)
    await consent.setPreference('creator', 'usage', false)
    expect(await login()).toBe(1)
    expect(facts()).toHaveLength(1)
  })
})
