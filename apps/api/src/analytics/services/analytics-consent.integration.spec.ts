/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { recordBusinessEvent, recordOutcomes, subscribeBusinessEvents } from '../../common/utils/business-event.util'
import { noAccountFacts } from '../../../test/no-account-facts'
import { AnalyticsService } from './analytics.service'
import { ConsoleAnalyticsController } from '../console-analytics.controller'
import { HubSpotSignupService } from './hubspot-signup.service'
import { RoutePath } from '../../../../shared/console-routes'
import { ConfigService } from '@nestjs/config'
import { configuration } from '../../config/configuration'
import { TypedConfigService } from '../../config/typed-config.service'
import { randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { metrics } from '@opentelemetry/api'
import { ProductAnalyticsConsent1795420800000 } from '../../migrations/pre-deploy/1795420800000-product-analytics-consent-migration'
import { AddSignupClaim1795996800000 } from '../../migrations/pre-deploy/1795996800000-add-signup-claim-migration'
import { AddRecordingPreference1797800000000 } from '../../migrations/pre-deploy/1797800000000-add-recording-preference-migration'
import { RestrictLegacyGrants1797868800000 } from '../../migrations/pre-deploy/1797868800000-restrict-legacy-grants-migration'
import { AddHubSpotClaim1798100000000 } from '../../migrations/pre-deploy/1798100000000-add-hubspot-claim-migration'
import { analyticsConsentCacheKey, AnalyticsConsentService } from './analytics-consent.service'
import { readPostHogRequest } from '../../../test/posthog-request'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip

databaseSuite('Product analytics consent in PostgreSQL', () => {
  const schema = 'analytics_' + randomUUID().replaceAll('-', '')
  const org = randomUUID()
  let observer: DataSource
  let redis: Redis
  let db: DataSource
  let consent: AnalyticsConsentService
  const options = {
    type: 'postgres' as const,
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database: process.env.DB_DATABASE,
  }
  const defaultConfig = new TypedConfigService(new ConfigService(configuration))
  const both = { users: ['member'], organizations: [org] }
  beforeAll(async () => {
    observer = await new DataSource(options).initialize()
    await observer.query(`CREATE SCHEMA "${schema}"`)
    db = await new DataSource({
      ...options,
      extra: { max: 3, options: '-c search_path=' + schema, application_name: schema },
    }).initialize()
    await db.query(
      'CREATE TABLE "user" (id varchar PRIMARY KEY, "createdAt" timestamptz DEFAULT now(), email varchar, "emailVerified" boolean DEFAULT false)',
    )
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY, "createdBy" varchar)')
    await db.query(
      'CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar, "isDefaultForUser" boolean DEFAULT false)',
    )
    const runner = db.createQueryRunner()
    try {
      await new ProductAnalyticsConsent1795420800000().up(runner)
      await new AddSignupClaim1795996800000().up(runner)
      await new AddRecordingPreference1797800000000().up(runner)
      await new RestrictLegacyGrants1797868800000().up(runner)
      await new AddHubSpotClaim1798100000000().up(runner)
    } finally {
      await runner.release()
    }
    await db.query("INSERT INTO \"user\" VALUES ('creator'), ('member'), ('old-notice')")
    await db.query("INSERT INTO organization VALUES ($1,'creator')", [org])
    await db.query("INSERT INTO organization_user VALUES ($1,'member')", [org])
    redis = new Redis({
      host: process.env.REDIS_HOST ?? '127.0.0.1',
      port: Number(process.env.REDIS_PORT ?? 6379),
      keyPrefix: schema + ':',
      lazyConnect: true,
      maxRetriesPerRequest: 0,
      commandTimeout: 1000,
    })
    await redis.connect()
    consent = new AnalyticsConsentService(db, redis, defaultConfig)
  })
  beforeEach(async () => {
    await db.query('TRUNCATE product_analytics_consent')
    await redis.del(
      analyticsConsentCacheKey('creator', org),
      analyticsConsentCacheKey('grant', 'creator'),
      analyticsConsentCacheKey('grant', 'member'),
    )
  })
  afterAll(async () => {
    redis?.disconnect()
    if (db?.isInitialized) await db.destroy()
    if (observer?.isInitialized) {
      await observer.query(`DROP SCHEMA "${schema}" CASCADE`)
      await observer.destroy()
    }
  })
  it.each(['untouched', 'usage', 'reports', 'recording', 'browser-disabled'] as const)(
    'claims the default organization once for %s accounts',
    async (setting) => {
      const enteredAt = new Date(Date.now() - 60_000)
      await db.query('INSERT INTO organization_user VALUES ($1,$2,true)', [org, 'creator'])
      try {
        if (setting === 'browser-disabled') {
          await consent.setPreference('creator', 'recording', false)
          await consent.setPreference('creator', 'reports', false)
        } else if (setting !== 'untouched') {
          await consent.setPreference('creator', setting, true)
        }
        const before = await consent.preference('creator')
        expect(await consent.claimSignupOrganization('creator', new Date(Date.now() - 86_400_100))).toBeUndefined()
        expect(await consent.claimSignupOrganization('creator', new Date(Date.now() + 60_000))).toBeUndefined()
        const claims = await Promise.all([
          consent.claimSignupOrganization('creator', enteredAt),
          consent.claimSignupOrganization('creator', enteredAt),
        ])
        expect(claims.filter((id) => id !== undefined)).toEqual([org])
        expect(await consent.preference('creator')).toEqual(before)
        if (setting !== 'reports') {
          expect(
            await db.query("SELECT allowed, notice_version FROM product_analytics_consent WHERE user_id = 'creator'"),
          ).toEqual([{ allowed: null, notice_version: 0 }])
        }
        const combined = await consent.decide('creator', true)
        if (setting === 'untouched') expect(combined.allowed).toBe(true)
        else expect(combined).toEqual(before)
        await consent.decide('creator', null)
        await consent.setPreference('creator', 'signup', true)
        await consent.setPreference('creator', 'recording', true)
        await consent.setPreference('creator', 'reports', true)
        expect(await consent.claimSignupOrganization('creator', enteredAt)).toBeUndefined()
        await consent.decide('creator', false)
        await consent.decide('creator', true)
        expect(await consent.claimSignupOrganization('creator', enteredAt)).toBeUndefined()
        await consent.decide('member', true)
        expect(await consent.claimSignupOrganization('member', enteredAt)).toBeUndefined()
      } finally {
        await db.query('DELETE FROM organization_user WHERE "userId" = $1', ['creator'])
      }
    },
  )

  it('requires a creator-owned default organization and a signup after entry for each account', async () => {
    const other = randomUUID()
    const enteredAt = new Date(Date.now() - 60_000)
    await db.query("INSERT INTO organization VALUES ($1,'member')", [other])
    await db.query("INSERT INTO organization_user VALUES ($1,'creator',true), ($2,'member',false)", [org, other])
    try {
      await db.query(
        `UPDATE organization_user SET "isDefaultForUser" = true WHERE "userId" = 'member' AND "organizationId" = $1`,
        [org],
      )
      expect(await consent.claimSignupOrganization('member', enteredAt)).toBeUndefined()
      await db.query(
        `UPDATE organization_user SET "isDefaultForUser" = ("organizationId" = $1) WHERE "userId" = 'member'`,
        [other],
      )
      expect(await consent.claimSignupOrganization('member', new Date())).toBeUndefined()
      expect(await consent.claimSignupOrganization('member', enteredAt)).toBe(other)
      expect(await consent.claimSignupOrganization('creator', enteredAt)).toBe(org)
    } finally {
      await db.query(`UPDATE organization_user SET "isDefaultForUser" = false WHERE "userId" = 'member'`)
      await db.query(`DELETE FROM organization_user WHERE "userId" = 'creator' OR "organizationId" = $1`, [other])
      await db.query('DELETE FROM organization WHERE id = $1', [other])
    }
  })

  it.each(['usage', 'signup'] as const)('blocks a signup claim with a %s veto', async (setting) => {
    const enteredAt = new Date(Date.now() - 60_000)
    await db.query('INSERT INTO organization_user VALUES ($1,$2,true)', [org, 'creator'])
    try {
      await consent.setPreference('creator', setting, false)
      expect(await consent.claimSignupOrganization('creator', enteredAt)).toBeUndefined()
      await consent.setPreference('creator', setting, true)
      expect(await consent.claimSignupOrganization('creator', enteredAt)).toBe(org)
    } finally {
      await db.query('DELETE FROM organization_user WHERE "userId" = $1', ['creator'])
    }
  })

  describe('HubSpot signup link', () => {
    const hutk = '0123456789abcdef0123456789abcdef'
    const email = 'new.member@example.test'
    let send: jest.SpyInstance
    let controller: ConsoleAnalyticsController
    const link = (organizationId = org) =>
      controller.linkHubSpotSignup({ userId: 'member' } as never, organizationId, { hutk })
    const claimed = async () => {
      const [row] = await db.query("SELECT hubspot_claimed FROM product_analytics_consent WHERE user_id = 'member'")
      return row?.hubspot_claimed ?? false
    }

    beforeEach(async () => {
      send = jest.spyOn(globalThis, 'fetch').mockImplementation(async () => new Response(null, { status: 200 }))
      await db.query(`UPDATE "user" SET email = $1, "emailVerified" = true, "createdAt" = now() WHERE id = 'member'`, [
        email,
      ])
      const hubspot = { portalId: '1', signupFormId: randomUUID(), region: 'na2', accessToken: 'token' }
      const config = { get: (key: string) => (key === 'hubspot' ? hubspot : undefined) } as TypedConfigService
      controller = new ConsoleAnalyticsController(consent, {} as never, new HubSpotSignupService(consent, config))
    })
    afterEach(() => send.mockRestore())

    it('sends the account email once across concurrent posts and organizations', async () => {
      const other = randomUUID()
      await db.query("INSERT INTO organization VALUES ($1,'member')", [other])
      await db.query("INSERT INTO organization_user VALUES ($1,'member')", [other])
      try {
        await Promise.all([link(), link()])
        await link(other)
        expect(send).toHaveBeenCalledTimes(1)
        expect(JSON.parse(send.mock.calls[0][1].body)).toMatchObject({
          fields: [{ name: 'email', value: email }],
          context: { hutk },
        })
      } finally {
        await db.query('DELETE FROM organization_user WHERE "organizationId" = $1', [other])
        await db.query('DELETE FROM organization WHERE id = $1', [other])
      }
    })

    it('sends nothing when the member refuses while the claim waits for that write', async () => {
      await consent.setPreference('member', 'signup', true)
      const refusal = db.createQueryRunner()
      try {
        await refusal.startTransaction()
        await refusal.query("UPDATE product_analytics_consent SET signup = false WHERE user_id = 'member'")
        const linked = link()
        const blocked = async () => {
          const waiting = `SELECT 1 FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock'`
          while (!(await observer.query(waiting, [schema])).length) await delay(10)
        }
        await Promise.race([linked, blocked()])
        await refusal.commitTransaction()
        await linked
      } finally {
        if (refusal.isTransactionActive) await refusal.rollbackTransaction()
        await refusal.release()
      }
      expect(send).not.toHaveBeenCalled()
      expect(await claimed()).toBe(false)
    })

    it.each([
      ['member', 'usage'],
      ['member', 'signup'],
      ['creator', 'usage'],
      ['creator', 'signup'],
    ] as const)('sends nothing while the %s has %s off, then allows one send', async (who, setting) => {
      await consent.setPreference(who, setting, false)
      await link()
      expect(send).not.toHaveBeenCalled()
      expect(await claimed()).toBe(false)
      await consent.setPreference(who, setting, true)
      await link()
      expect(send).toHaveBeenCalledTimes(1)
    })

    it.each([
      ['an unverified email', `"emailVerified" = false`],
      ['no email', 'email = NULL'],
      ['an empty email', `email = ''`],
      ['an account over a day old', `"createdAt" = now() - interval '25 hours'`],
    ])('does not claim an account with %s', async (_case, change) => {
      await db.query(`UPDATE "user" SET ${change} WHERE id = 'member'`)
      await link()
      expect(send).not.toHaveBeenCalled()
      expect(await claimed()).toBe(false)
    })

    it('does not claim for an organization the account is not in', async () => {
      expect(await consent.claimHubSpotSignup('creator', org)).toBeUndefined()
      expect(await consent.claimHubSpotSignup('member', randomUUID())).toBeUndefined()
      expect(await claimed()).toBe(false)
    })

    it('leaves the PostHog signup claim and saved choices alone', async () => {
      const own = randomUUID()
      await db.query("INSERT INTO organization VALUES ($1,'member')", [own])
      await db.query("INSERT INTO organization_user VALUES ($1,'member',true)", [own])
      try {
        const before = await consent.preference('member')
        expect(await consent.claimHubSpotSignup('member', own)).toBe(email)
        expect(await consent.preference('member')).toEqual(before)
        expect(await consent.claimSignupOrganization('member', new Date(Date.now() - 60_000))).toBe(own)
        expect(await consent.claimHubSpotSignup('member', own)).toBeUndefined()
        expect((await consent.decide('member', true)).allowed).toBe(true)
      } finally {
        await db.query('DELETE FROM organization_user WHERE "organizationId" = $1', [own])
        await db.query('DELETE FROM organization WHERE id = $1', [own])
      }
    })
  })

  it('sends events for undecided subjects and nothing once the member or creator is off', async () => {
    const send = jest.fn(async () => {})
    const userOnly = { users: ['member'], organizations: [] }
    const orgOnly = { users: [], organizations: [org] }
    expect(await consent.preference('member')).toMatchObject({
      allowed: null,
      decidedAt: null,
      recording: true,
      reports: true,
      signup: true,
    })
    await expect(consent.requireMember('creator', org)).rejects.toThrow('membership')
    await consent.requireMember('member', org)
    expect(await consent.consolePreference('member', org)).toMatchObject({
      allowed: null,
      recording: true,
      reports: true,
      signup: true,
      recordingEnabled: true,
      reportsEnabled: true,
      signupEnabled: true,
      usage: true,
      enabledFrom: null,
    })
    expect(await consent.dispatch(both, new Date(), send)).toBe(true)
    expect(await consent.dispatch(both, new Date(), send, undefined, 'signup')).toBe(true)
    await consent.decide('member', true)
    await delay(3)
    expect(await consent.dispatch(userOnly, new Date(), send)).toBe(true)
    expect(await consent.dispatch(both, new Date(), send)).toBe(true)
    const first = await consent.decide('creator', true)
    expect(await consent.decide('creator', true)).toEqual(first)
    await delay(3)
    expect((await consent.consolePreference('member', org)).enabledFrom).toBe(first.decidedAt)
    expect(await consent.dispatch(both, new Date(), send)).toBe(true)
    expect(await consent.dispatch(both, new Date(), send, undefined, 'signup')).toBe(true)
    expect(send).toHaveBeenCalledTimes(6)
    expect(await consent.dispatch({ users: [], organizations: [] }, new Date(), send)).toBe(false)
    expect(await consent.dispatch({ users: ['member'], organizations: [randomUUID()] }, new Date(), send)).toBe(false)
    await consent.decide('member', false)
    expect(await consent.consolePreference('member', org)).toMatchObject({ allowed: false, usage: false })
    expect(await consent.dispatch(both, new Date(), send)).toBe(false)
    expect(await consent.dispatch(orgOnly, new Date(), send)).toBe(true)
    await consent.decide('member', null)
    await consent.decide('creator', false)
    expect(await consent.consolePreference('member', org)).toMatchObject({ allowed: null, usage: false })
    expect(await consent.dispatch(both, new Date(), send)).toBe(false)
    expect(await consent.dispatch(userOnly, new Date(), send)).toBe(true)
    expect(send).toHaveBeenCalledTimes(8)
  })
  it('treats legacy null as usage without recording or a grant, even for older readers', async () => {
    await consent.decide('member', false)
    expect(await consent.decide('member', null)).toEqual({
      allowed: null,
      recording: false,
      reports: false,
      signup: false,
      version: expect.any(Number),
      decidedAt: null,
    })
    expect(await consent.consolePreference('member', org)).toMatchObject({
      usage: true,
      recordingEnabled: false,
      reportsEnabled: false,
      signupEnabled: false,
    })
    const [oldReader] = await db.query(
      `SELECT CASE WHEN NOT allowed THEN 'off' WHEN notice_version = 2 THEN 'granted' END AS decision
       FROM product_analytics_consent WHERE user_id = 'member'`,
    )
    expect(oldReader.decision).toBeNull()
    await expect(
      db.query("UPDATE product_analytics_consent SET notice_version = 2 WHERE user_id = 'member'"),
    ).rejects.toThrow('check constraint')
    await expect(
      db.query("INSERT INTO product_analytics_consent (user_id, allowed, notice_version) VALUES ('creator',NULL,2)"),
    ).rejects.toThrow('analytics_null_notice')
    await expect(
      db.query("INSERT INTO product_analytics_consent (user_id, allowed, notice_version) VALUES ('creator',NULL,NULL)"),
    ).rejects.toThrow('not-null constraint')
    await consent.decide('creator', true)
    await consent.setPreference('member', 'recording', true)
    expect(await consent.consolePreference('member', org)).toMatchObject({
      recordingEnabled: true,
      reportsEnabled: false,
      signupEnabled: false,
    })
    expect(await consent.decide('member', true)).toMatchObject({
      allowed: null,
      recording: true,
      reports: false,
      signup: false,
    })
  })

  it('protects refusals already stored before the upgrade while preserving claim and grant times', async () => {
    const restriction = new RestrictLegacyGrants1797868800000()
    const runner = db.createQueryRunner()
    try {
      await restriction.down(runner)
      await runner.query(`INSERT INTO product_analytics_consent
        (user_id, allowed, notice_version, recording, signup_claimed)
        VALUES ('member', true, 2, false, true), ('creator', false, 2, true, false)`)
      const before = await consent.preference('member')
      await restriction.up(runner)
      expect((await consent.decide('creator', null)).allowed).toBe(false)
      expect(await consent.decide('member', true)).toEqual(before)
      const [member] = await db.query("SELECT signup_claimed FROM product_analytics_consent WHERE user_id = 'member'")
      expect(member.signup_claimed).toBe(true)
      await runner.startTransaction()
      await expect(restriction.down(runner)).rejects.toThrow('preserve saved refusals')
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
    }
  })

  it('checks null decisions even without the separate NOT NULL guarantee on notice_version', async () => {
    const runner = db.createQueryRunner()
    try {
      await runner.startTransaction()
      await runner.query('ALTER TABLE product_analytics_consent ALTER COLUMN notice_version DROP NOT NULL')
      await expect(
        runner.query(
          "INSERT INTO product_analytics_consent (user_id, allowed, notice_version) VALUES ('member',NULL,NULL)",
        ),
      ).rejects.toThrow('analytics_null_notice')
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
    }
  })

  describe.each(['member', 'creator'])('%s preferences', (id) => {
    it.each([
      [true, true, true],
      [true, true, false],
      [true, false, true],
      [true, false, false],
      [false, true, true],
      [false, true, false],
      [false, false, true],
      [false, false, false],
    ])('recording %s, reports %s, signup %s', async (recording, reports, signup) => {
      await consent.decide(id === 'member' ? 'creator' : 'member', true)
      if (!recording) await consent.setPreference(id, 'recording', false)
      if (!reports) await consent.setPreference(id, 'reports', false)
      if (!signup) await consent.setPreference(id, 'signup', false)
      expect(await consent.preference(id)).toMatchObject({ recording, reports, signup, allowed: null, decidedAt: null })
      expect(await consent.consolePreference('member', org)).toMatchObject({
        usage: true,
        recordingEnabled: recording,
        reportsEnabled: reports,
        signupEnabled: signup,
        enabledFrom: null,
      })
      expect(await consent.dispatch(both, new Date(), jest.fn(), undefined, 'signup')).toBe(signup)
      expect(await consent.dispatch(both, new Date(), jest.fn())).toBe(true)
      await consent.setPreference(id, 'usage', false)
      expect(await consent.preference(id)).toMatchObject({ recording, reports, signup, allowed: false })
      expect(await consent.consolePreference('member', org)).toMatchObject({
        usage: false,
        recordingEnabled: false,
        reportsEnabled: false,
        signupEnabled: false,
        enabledFrom: null,
      })
      expect(await consent.dispatch(both, new Date(), jest.fn(), undefined, 'signup')).toBe(false)
      expect(await consent.dispatch(both, new Date(), jest.fn())).toBe(false)
      await consent.setPreference(id, 'usage', true)
      expect(await consent.consolePreference('member', org)).toMatchObject({
        usage: true,
        recordingEnabled: recording,
        reportsEnabled: reports,
        signupEnabled: signup,
        enabledFrom: null,
      })
    })
  })

  it.each(['member', 'creator'])('blocks stale enables during a %s usage veto', async (id) => {
    await consent.decide('member', true)
    await consent.decide('creator', true)
    await consent.setPreference(id, 'recording', false)
    await consent.setPreference(id, 'reports', false)
    await consent.setPreference(id, 'signup', false)
    await consent.setPreference(id, 'usage', false)
    for (const setting of ['recording', 'reports', 'signup'] as const) {
      expect(await consent.setPreference(id, setting, true)).toMatchObject({
        allowed: false,
        recording: false,
        reports: false,
        signup: false,
      })
    }
    await consent.setPreference(id, 'usage', true)
    expect(await consent.consolePreference('member', org)).toMatchObject({
      usage: true,
      recordingEnabled: false,
      reportsEnabled: false,
      signupEnabled: false,
    })
    await consent.decide(id, true)
    expect(await consent.consolePreference('member', org)).toMatchObject({
      recordingEnabled: false,
      reportsEnabled: false,
      signupEnabled: false,
    })
  })

  it.each(['member', 'creator'])('keeps independent %s refusals when combined writes arrive late', async (id) => {
    await consent.decide(id, true)
    const refused = await consent.setPreference(id, 'usage', false)
    for (const choice of [true, null]) {
      expect(await consent.decide(id, choice)).toEqual(refused)
      expect((await consent.consolePreference('member', org)).usage).toBe(false)
    }
    await consent.setPreference(id, 'usage', true)
    const reportsOff = await consent.setPreference(id, 'reports', false)
    expect(await consent.decide(id, true)).toEqual(reportsOff)
    expect((await consent.consolePreference('member', org)).reportsEnabled).toBe(false)
    await consent.setPreference(id, 'reports', true)
    expect((await consent.consolePreference('member', org)).reportsEnabled).toBe(true)
  })

  it('keeps combined withdrawals and protects a repeated usage refusal from an older Console', async () => {
    await consent.decide('member', false)
    await consent.decide('member', null)
    expect(await consent.decide('member', true)).toMatchObject({ allowed: true, recording: true, reports: true })
    await consent.setPreference('member', 'reports', true)
    expect(await consent.decide('member', null)).toMatchObject({ recording: false, reports: false, signup: false })
    expect((await consent.decide('member', false)).allowed).toBe(false)
    expect((await consent.decide('member', true)).allowed).toBe(false)

    const refused = await consent.decide('creator', false)
    expect(await consent.setPreference('creator', 'usage', false)).toEqual(refused)
    expect(await consent.decide('creator', null)).toEqual(refused)
  })

  it('preserves the reports timestamp until withdrawal and uses a fresh time on regrant', async () => {
    await consent.decide('creator', true)
    await consent.setPreference('member', 'recording', true)
    const first = await consent.setPreference('member', 'reports', true)
    expect(first.allowed).toBe(true)
    expect(first.decidedAt).toBeTruthy()
    await delay(5)
    await consent.setPreference('member', 'signup', false)
    for (const setting of ['signup', 'usage', 'recording', 'reports'] as const) {
      expect(await consent.setPreference('member', setting, true)).toEqual(first)
    }
    expect((await consent.consolePreference('member', org)).enabledFrom).toBe(first.decidedAt)
    await consent.setPreference('member', 'recording', false)
    expect(await consent.preference('member')).toEqual({ ...first, recording: false })
    expect(await consent.consolePreference('member', org)).toMatchObject({
      recordingEnabled: false,
      reportsEnabled: true,
      enabledFrom: null,
    })
    await consent.setPreference('member', 'recording', true)
    expect((await consent.consolePreference('member', org)).enabledFrom).toBe(first.decidedAt)
    await consent.setPreference('member', 'recording', false)
    expect(await consent.decide('member', true)).toEqual({ ...first, recording: false })
    expect(await consent.setPreference('member', 'recording', true)).toEqual(first)
    await consent.setPreference('member', 'reports', false)
    expect(await consent.consolePreference('member', org)).toMatchObject({
      recordingEnabled: true,
      reportsEnabled: false,
      enabledFrom: null,
    })
    const second = await consent.setPreference('member', 'reports', true)
    expect(Date.parse(second.decidedAt ?? '')).toBeGreaterThan(Date.parse(first.decidedAt ?? ''))
  })

  it('keeps the usage and signup refusals when concurrent browser grants race them', async () => {
    await Promise.all([
      consent.setPreference('member', 'usage', false),
      consent.setPreference('member', 'recording', true),
      consent.setPreference('member', 'reports', true),
      consent.setPreference('member', 'signup', false),
    ])
    expect(await consent.preference('member')).toMatchObject({
      allowed: false,
      recording: true,
      reports: true,
      signup: false,
    })
    expect(await consent.setPreference('member', 'usage', true)).toMatchObject({
      allowed: null,
      recording: true,
      reports: true,
      signup: false,
    })
  })

  it('keeps all three refusals when saved concurrently with a usage withdrawal', async () => {
    await Promise.all([
      consent.setPreference('member', 'usage', false),
      consent.setPreference('member', 'recording', false),
      consent.setPreference('member', 'reports', false),
      consent.setPreference('member', 'signup', false),
    ])
    expect(await consent.setPreference('member', 'usage', true)).toMatchObject({
      allowed: null,
      recording: false,
      reports: false,
      signup: false,
    })
  })

  it('applies defaults without changing original notice versions, grant times, usage vetoes or claims', async () => {
    const migration = new AddRecordingPreference1797800000000()
    const runner = db.createQueryRunner()
    try {
      await migration.down(runner)
      await runner.query(`INSERT INTO product_analytics_consent (user_id, allowed, notice_version, signup_claimed)
        VALUES ('member',true,2,true),('creator',false,1,false),('old-notice',true,1,false)`)
      const existing = await db.query(
        'SELECT user_id, allowed, notice_version, decided_at, signup_claimed FROM product_analytics_consent ORDER BY user_id',
      )
      await migration.up(runner)
      expect(await consent.preference('member')).toMatchObject({
        allowed: true,
        recording: true,
        reports: true,
        signup: true,
      })
      expect(await consent.preference('creator')).toMatchObject({
        allowed: false,
        recording: true,
        reports: true,
        signup: true,
      })
      expect(await consent.preference('old-notice')).toMatchObject({
        allowed: null,
        decidedAt: null,
        recording: true,
        reports: true,
        signup: true,
      })
      expect(
        await db.query(
          'SELECT user_id, allowed, notice_version, decided_at, signup_claimed FROM product_analytics_consent ORDER BY user_id',
        ),
      ).toEqual(existing)
      await migration.down(runner)
      await migration.up(runner)
      await consent.setPreference('old-notice', 'recording', false)
      await consent.setPreference('old-notice', 'reports', true)
      expect(await consent.preference('old-notice')).toMatchObject({ recording: false, reports: true })
      await consent.setPreference('old-notice', 'signup', false)
      expect(await consent.preference('old-notice')).toMatchObject({ recording: false, reports: true, signup: false })
    } finally {
      await runner.release()
    }
  })

  it.each(['recording', 'reports', 'signup'] as const)(
    'prevents rollback from losing a separate %s veto',
    async (setting) => {
      const migration = new AddRecordingPreference1797800000000()
      const runner = db.createQueryRunner()
      try {
        await consent.decide('member', true)
        await consent.setPreference('member', setting, false)
        await consent.setPreference('member', 'usage', false)
        await runner.startTransaction()
        await expect(migration.down(runner)).rejects.toThrow('preserve saved refusals')
        await runner.rollbackTransaction()
        expect((await consent.preference('member'))[setting]).toBe(false)
      } finally {
        if (runner.isTransactionActive) await runner.rollbackTransaction()
        await runner.release()
      }
    },
  )

  it('retains usage denials from previous notices and requires a known organization creator', async () => {
    await db.query(
      "INSERT INTO product_analytics_consent (user_id, allowed, notice_version) VALUES ('creator',false,1)",
    )
    expect(await consent.consolePreference('member', org)).toMatchObject({
      usage: false,
      recordingEnabled: false,
      reportsEnabled: false,
      signupEnabled: false,
    })
    expect(await consent.dispatch(both, new Date(), jest.fn(), undefined, 'signup')).toBe(false)
    await expect(consent.consolePreference('creator', org)).rejects.toThrow('membership')
    const other = randomUUID()
    await db.query("INSERT INTO organization VALUES ($1, 'unknown')", [other])
    await db.query("INSERT INTO organization_user VALUES ($1, 'member')", [other])
    expect(await consent.consolePreference('member', other)).toMatchObject({
      usage: false,
      recordingEnabled: false,
      reportsEnabled: false,
      signupEnabled: false,
    })
    await db.query("INSERT INTO organization_user VALUES ($1, 'unknown')", [org])
    await expect(consent.consolePreference('unknown', org)).rejects.toThrow('membership')
    const unknown = { users: ['unknown'], organizations: [] }
    expect(await consent.dispatch(unknown, new Date(), jest.fn(), undefined, 'signup')).toBe(false)
    expect(await consent.dispatch(unknown, new Date(), jest.fn())).toBe(false)
  })

  it.each(['member', 'creator'])('rechecks the %s at signup dispatch if cache invalidation fails', async (id) => {
    // A usage event has cached the default before the signup report is delivered.
    expect(await consent.dispatch(both, new Date(), jest.fn())).toBe(true)
    const key = analyticsConsentCacheKey('grant', id)
    const invalidate = jest.spyOn(redis, 'del').mockRejectedValueOnce(new Error('offline'))
    try {
      await consent.setPreference(id, 'signup', false)
      expect(await redis.get(key)).toBe('default')
      const send = jest.fn()
      expect(await consent.dispatch(both, new Date(), send, undefined, 'signup')).toBe(false)
      expect(send).not.toHaveBeenCalled()
    } finally {
      invalidate.mockRestore()
    }
  })

  it('lets all three defaults apply without a current grant or compatibility timestamp', async () => {
    const send = jest.fn(async () => {})
    const before = new Date()
    await delay(5)
    await consent.decide('creator', true)
    await consent.decide('member', true)
    expect(await consent.dispatch(both, before, send, undefined, 'signup')).toBe(true)
    await db.query("UPDATE product_analytics_consent SET notice_version = 1 WHERE user_id = 'member'")
    expect(await consent.consolePreference('member', org)).toMatchObject({
      allowed: null,
      recordingEnabled: true,
      reportsEnabled: true,
      signupEnabled: true,
      enabledFrom: null,
    })
    await consent.setPreference('member', 'recording', false)
    expect(await consent.consolePreference('member', org)).toMatchObject({
      allowed: null,
      recordingEnabled: false,
      reportsEnabled: true,
      signupEnabled: true,
      enabledFrom: null,
    })
    expect(await consent.dispatch(both, before, send, undefined, 'signup')).toBe(true)
    expect(send).toHaveBeenCalledTimes(2)
  })
  it('shares 30-second decisions and coalesces cold reads during concurrent creates', async () => {
    await consent.decide('creator', true)
    await consent.decide('member', true)
    await delay(3)
    const send = jest.fn(async () => {})
    const reads = jest.spyOn(db, 'query')
    try {
      await Promise.all(Array.from({ length: 32 }, () => consent.dispatch(both, new Date(), send)))
      expect(reads).toHaveBeenCalledTimes(3)
      expect(send).toHaveBeenCalledTimes(32)
      const other = new AnalyticsConsentService(db, redis, defaultConfig)
      await other.dispatch(both, new Date(), send)
      expect(send).toHaveBeenCalledTimes(33)
      expect(reads).toHaveBeenCalledTimes(3)
      const key = analyticsConsentCacheKey('grant', 'creator')
      expect(await redis.pttl(key)).toBeGreaterThan(0)
      expect(await redis.pttl(key)).toBeLessThanOrEqual(30_000)
      await db.query("UPDATE product_analytics_consent SET allowed = false WHERE user_id = 'creator'")
      await redis.pexpire(key, 1)
      await delay(5)
      expect(await other.dispatch(both, new Date(), send)).toBe(false)
      reads.mockClear()
      expect(await consent.dispatch(both, new Date(), send)).toBe(false)
      expect(reads).not.toHaveBeenCalled()
    } finally {
      reads.mockRestore()
    }
  })
  it('drops analytics without querying PostgreSQL when Redis is offline', async () => {
    const offline = redis.duplicate({ lazyConnect: true })
    const reads = jest.spyOn(db, 'query')
    const send = jest.fn(async () => {})
    try {
      expect(await new AnalyticsConsentService(db, offline, defaultConfig).dispatch(both, new Date(), send)).toBe(false)
      expect(reads).not.toHaveBeenCalled()
      expect(send).not.toHaveBeenCalled()
    } finally {
      offline.disconnect()
      reads.mockRestore()
    }
  })
  it.each([
    [true, true, 1],
    [null, null, 1],
    [true, null, 1],
    [false, true, 0],
    [true, false, 0],
  ])(
    'delivers onboarding with viewer choice %s and creator choice %s (%i requests)',
    async (viewer, creator, count) => {
      await consent.decide('member', viewer)
      await consent.decide('creator', creator)
      await delay(3)
      const received: unknown[] = []
      const server = createServer(async (req, res) => {
        received.push(await readPostHogRequest(req))
        res.writeHead(200).end('{"results":{}}')
      })
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
      const config: Record<string, string> = {
        'posthog.apiKey': 'phc_test',
        'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
      }
      const analytics = new AnalyticsService(
        { get: (key: string) => config[key] } as TypedConfigService,
        consent,
        noAccountFacts,
      )
      const console = new ConsoleAnalyticsController(consent, analytics, {} as never)
      try {
        const occurredAt = new Date().toISOString()
        await console.record({ userId: 'member' } as Parameters<typeof console.record>[0], org, {
          event: 'console_onboarding_step',
          page: RoutePath.QUICKSTART,
          occurredAt,
          action: 'quickstart_template_selected',
          control: 'button',
          selection: 'node',
        })
        await analytics.onApplicationShutdown()
        expect(received).toHaveLength(count)
        if (count) {
          expect(received[0]).toMatchObject({
            batch: [
              {
                event: 'console_onboarding_step',
                timestamp: occurredAt,
                distinct_id: 'member',
                properties: {
                  $groups: { organization: org },
                  action: 'quickstart_template_selected',
                  selection: 'node',
                },
              },
            ],
          })
        }
      } finally {
        await analytics.onApplicationShutdown()
        await new Promise<void>((resolve) => server.close(() => resolve()))
      }
    },
  )
  it.each(['account', 'organization'] as const)(
    'sends a registration whose %s was looked up before its transaction committed',
    async (lookedUp) => {
      const userId = 'new-' + randomUUID()
      const organizationId = randomUUID()
      const received: { event: string; distinct_id: string; properties: Record<string, unknown> }[] = []
      const server = createServer(async (req, res) => {
        received.push(...(await readPostHogRequest(req)).batch)
        res.writeHead(200).end('{"results":{}}')
      })
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
      const config: Record<string, string> = {
        'posthog.apiKey': 'phc_test',
        'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
      }
      const analytics = new AnalyticsService(
        { get: (key: string) => config[key] } as TypedConfigService,
        consent,
        noAccountFacts,
      )
      const insertUser = 'INSERT INTO "user" (id) VALUES ($1)'
      // An account committed earlier leaves the organization as the only subject still missing.
      if (lookedUp === 'organization') await db.query(insertUser, [userId])
      try {
        await recordOutcomes(
          { name: 'user.registration', correlationId: userId },
          () =>
            db.transaction(async (manager) => {
              if (lookedUp === 'account') await manager.query(insertUser, [userId])
              await manager.query('INSERT INTO organization VALUES ($1, $2)', [organizationId, userId])
              if (lookedUp === 'organization') {
                analytics.groupIdentify({ groupType: 'organization', groupKey: organizationId })
              }
              // Finish the lookups while only this connection sees the new rows.
              await Promise.all(analytics['pending'])
            }),
          () => 'registration_failed',
          () => organizationId,
        )
        await Promise.all(analytics['pending'])
        expect(received.filter(({ properties }) => properties['event.outcome'] === 'success')).toEqual([
          expect.objectContaining({
            event: 'user.registration',
            distinct_id: userId,
            properties: expect.objectContaining({ $groups: { organization: organizationId } }),
          }),
        ])
      } finally {
        await analytics.onApplicationShutdown()
        await new Promise<void>((resolve) => server.close(() => resolve()))
        await db.query('DELETE FROM organization WHERE id = $1', [organizationId])
        await db.query('DELETE FROM "user" WHERE id = $1', [userId])
      }
    },
  )

  it('sends one tunnel event per organization and hour across API instances, and every SSH event', async () => {
    const received: { uuid: string; properties: Record<string, unknown> }[] = []
    let status = 200
    const server = createServer(async (req, res) => {
      received.push(...(await readPostHogRequest(req)).batch)
      res.writeHead(status).end('{"results":{}}')
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const config: Record<string, string> = {
      'posthog.apiKey': 'phc_test',
      'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
    }
    // Both instances observe every recorded event, so each event also races itself.
    const instances = [consent, new AnalyticsConsentService(db, redis, defaultConfig)].map(
      (choices) =>
        new AnalyticsService({ get: (key: string) => config[key] } as TypedConfigService, choices, noAccountFacts),
    )
    const yesterday = new Date(Date.now() - 86_400_000).toISOString().slice(0, 10)
    const use = async (time: string, count = 1, name: 'tunnel' | 'ssh' = 'tunnel') => {
      received.length = 0
      for (let i = 0; i < count; i++) {
        recordBusinessEvent({
          name: 'cloud.feature.use',
          outcome: 'success',
          organizationId: org,
          correlationId: 'box-' + i,
          occurredAt: new Date(`${yesterday}T${time}Z`),
          feature:
            name === 'ssh'
              ? { name, evidence: 'authenticated_session', source: 'runner' }
              : { name, evidence: 'successful_request', source: 'proxy' },
        })
      }
      await Promise.all(instances.flatMap((analytics) => [...analytics['pending']]))
      return received.length
    }
    const logged = jest.fn()
    const unsubscribe = subscribeBusinessEvents(logged)
    try {
      expect(await use('10:00:00', 50)).toBe(1)
      expect(logged).toHaveBeenCalledTimes(50)
      expect(await use('10:59:59')).toBe(0)
      expect(await use('11:00:00')).toBe(1)
      expect(await redis.ttl(`analytics:tunnel-use:${org}:${yesterday}T10`)).toBeGreaterThan(7 * 86_400)

      status = 503
      await use('12:00:00')
      status = 200
      expect(await use('12:30:00')).toBe(1)
      expect(await use('12:45:00')).toBe(0)

      expect(await use('10:00:00', 2, 'ssh')).toBe(2 * instances.length)

      const claim = jest.spyOn(redis, 'set').mockRejectedValue(new Error('redis failed'))
      expect(await use('13:00:00')).toBe(0)
      claim.mockRestore()

      await consent.decide('creator', false)
      await delay(5)
      expect(await use('14:00:00')).toBe(0)
      expect(await redis.exists(`analytics:tunnel-use:${org}:${yesterday}T14`)).toBe(0)
    } finally {
      unsubscribe()
      await Promise.all(instances.map((analytics) => analytics.onApplicationShutdown()))
      await new Promise<void>((resolve) => server.close(() => resolve()))
    }
  })

  it('sends balance changes without a person until the creator turns analytics off', async () => {
    const sent: Record<string, any>[] = []
    const server = createServer(async (req, res) => {
      sent.push(...(await readPostHogRequest(req)).batch)
      res.writeHead(200).end('{"results":{}}')
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const config: Record<string, string> = {
      'posthog.apiKey': 'phc_test',
      'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
    }
    const analytics = new AnalyticsService(
      { get: (key: string) => config[key] } as TypedConfigService,
      consent,
      noAccountFacts,
    )
    const record = (name: 'org.balance_exhausted' | 'org.balance_restored') =>
      recordBusinessEvent({ name, outcome: 'success', correlationId: org, organizationId: org })
    try {
      record('org.balance_exhausted')
      await delay(50)
      await consent.decide('creator', false)
      await delay(5)
      record('org.balance_restored')
      await analytics.onApplicationShutdown()
      expect(sent.map(({ event }) => event)).toEqual(['org.balance_exhausted'])
      expect(sent[0]).toMatchObject({
        distinct_id: `anonymous:${org}`,
        options: { process_person_profile: false },
        properties: { 'organization.id': org, activity_schema: '1' },
      })
    } finally {
      await analytics.onApplicationShutdown()
      await new Promise<void>((resolve) => server.close(() => resolve()))
    }
  })

  it('sends CI webhook usage until the creator turns analytics off', async () => {
    const jobs: string[] = []
    const server = createServer(async (req, res) => {
      const { batch } = await readPostHogRequest(req)
      jobs.push(batch[0].properties['correlation.id'])
      res.writeHead(200).end('{"results":{}}')
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const config: Record<string, string> = {
      'posthog.apiKey': 'phc_test',
      'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
    }
    const analytics = new AnalyticsService(
      { get: (key: string) => config[key] } as TypedConfigService,
      consent,
      noAccountFacts,
    )
    try {
      const before = new Date()
      await delay(5)
      await consent.decide('creator', true)
      await delay(5)
      const record = (correlationId: string, createdAt: Date) =>
        recordBusinessEvent({
          name: 'cloud.feature.use',
          outcome: 'success',
          organizationId: org,
          correlationId,
          feature: { name: 'ci', evidence: 'runner_started', source: 'api', ciJobCreatedAt: createdAt },
        })
      record('before-grant', before)
      record('after-grant', new Date())
      await delay(50)
      await consent.decide('creator', false)
      await delay(5)
      record('after-off', new Date())
      await analytics.onApplicationShutdown()
      expect(jobs.sort()).toEqual(['after-grant', 'before-grant'])
    } finally {
      await analytics.onApplicationShutdown()
      await new Promise<void>((resolve) => server.close(() => resolve()))
    }
  })
  it.each([
    [3, 2],
    [2, 1],
    [1, 0],
  ])('limits cold analytics SQL reads for a pool of %i to %i', async (poolSize, limit) => {
    const pool = new DataSource({ ...options, extra: { max: poolSize } })
    const limited = new AnalyticsConsentService(pool, redis, defaultConfig)
    let release!: () => void
    const blocked = new Promise<void>((resolve) => {
      release = resolve
    })
    let inUse = 0,
      peak = 0
    const read = jest.spyOn(pool, 'query').mockImplementation(async () => {
      inUse++
      peak = Math.max(peak, inUse)
      try {
        await blocked
        return [{ value: '1' }]
      } finally {
        inUse--
      }
    })
    const cache = jest.spyOn(redis, 'get').mockResolvedValue(null)
    const send = jest.fn(async () => {})
    const deliveries = Promise.all(
      Array.from({ length: 6 }, () => limited.dispatch({ users: [randomUUID()], organizations: [] }, new Date(), send)),
    )
    try {
      await new Promise<void>((resolve) => setImmediate(resolve))
      expect(inUse).toBe(limit)
    } finally {
      release()
      await deliveries
      read.mockRestore()
      cache.mockRestore()
    }
    expect(peak).toBe(limit)
    expect(send).toHaveBeenCalledTimes(limit ? 6 : 0)
  })

  it.each([1000, 3])('admits warm events when the configured backlog of %i cold events is full', async (limit) => {
    const meter = metrics.getMeter('')
    const add = jest.fn()
    jest.spyOn(meter, 'createCounter').mockReturnValue({ add })
    jest.spyOn(metrics, 'getMeter').mockReturnValue(meter)
    const settings = new TypedConfigService(new ConfigService({ posthog: { consentBacklogLimit: limit } }))
    const limited = new AnalyticsConsentService(db, redis, settings)
    let release!: () => void
    const blocked = new Promise<void>((resolve) => {
      release = resolve
    })
    const read = jest.spyOn(db, 'query').mockImplementation(async () => {
      await blocked
      return [{ value: '1' }]
    })
    const cache = jest
      .spyOn(redis, 'get')
      .mockImplementation(async (key) => (key === analyticsConsentCacheKey('grant', 'warm') ? '1' : null))
    const cold = jest.fn(async () => {})
    const warm = jest.fn(async () => {})
    const at = new Date()
    const dispatch = (id: string, send: () => Promise<void>) =>
      limited.dispatch({ users: [id], organizations: [] }, at, send)
    try {
      const deliveries = Array.from({ length: limit + 1 }, () => dispatch('cold', cold))
      try {
        await new Promise<void>((resolve) => setImmediate(resolve))
        expect(await dispatch('warm', warm)).toBe(true)
        expect(warm).toHaveBeenCalledTimes(1)
        expect(cold).not.toHaveBeenCalled()
        expect(read).toHaveBeenCalledTimes(1)
      } finally {
        release()
        await Promise.all(deliveries)
      }
      expect(cold).toHaveBeenCalledTimes(limit)
      expect(add.mock.calls).toEqual([[1]])
      expect(await dispatch('cold', cold)).toBe(true)
    } finally {
      read.mockRestore()
      cache.mockRestore()
      jest.restoreAllMocks()
    }
  })

  it('allows business queries and checks new consent while an HTTP transfer is stalled', async () => {
    await consent.decide('member', true)
    await delay(3)
    let count = 0
    let full!: () => void
    const saturated = new Promise<void>((resolve) => {
      full = resolve
    })
    const receiver = createServer((req) => {
      req.resume()
      count++
      full()
    })
    await new Promise<void>((resolve) => receiver.listen(0, '127.0.0.1', resolve))
    const config: Record<string, unknown> = {
      'posthog.apiKey': 'phc_test',
      'posthog.host': 'http://127.0.0.1:' + (receiver.address() as AddressInfo).port,
    }
    const analytics = new AnalyticsService(
      { get: (key: string) => config[key] } as TypedConfigService,
      consent,
      noAccountFacts,
    )
    try {
      const record = () =>
        analytics.capture({ event: 'test', distinctId: 'member' }, { users: ['member'], organizations: [] })
      record()
      await saturated
      expect(await db.query('SELECT 1 AS available')).toEqual([{ available: 1 }])
      await consent.decide('member', false)
      record()
      await analytics.onApplicationShutdown()
      expect(count).toBe(1)
    } finally {
      receiver.closeAllConnections()
      await new Promise<void>((r) => receiver.close(() => r()))
      await analytics.onApplicationShutdown()
    }
  })

  it('lets withdrawal finish while an already admitted transfer is still running', async () => {
    await consent.decide('creator', true)
    await consent.decide('member', true)
    await delay(3)
    let entered!: () => void
    let finish!: () => void
    const started = new Promise<void>((resolve) => {
      entered = resolve
    })
    const barrier = new Promise<void>((resolve) => {
      finish = resolve
    })
    const transfer = consent.dispatch(both, new Date(), async () => {
      entered()
      await barrier
    })
    await started
    const withdrawal = consent.decide('creator', false)
    let timeout: ReturnType<typeof setTimeout> | undefined
    try {
      await Promise.race([
        withdrawal,
        new Promise((_resolve, reject) => {
          timeout = setTimeout(() => reject(new Error('withdrawal waited for PostHog')), 1500)
        }),
      ])
      expect(await consent.dispatch(both, new Date(), jest.fn())).toBe(false)
    } finally {
      clearTimeout(timeout)
      finish()
      await Promise.all([transfer, withdrawal])
    }
  })
})
