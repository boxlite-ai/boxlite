/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomBytes, randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { analyticsConsentCacheKey, AnalyticsConsentService } from '../analytics/services/analytics-consent.service'
import { ProductAnalyticsConsent1795420800000 } from '../migrations/pre-deploy/1795420800000-product-analytics-consent-migration'
import { AddRecordingPreference1797800000000 } from '../migrations/pre-deploy/1797800000000-add-recording-preference-migration'
import { RestrictLegacyGrants1797868800000 } from '../migrations/pre-deploy/1797868800000-restrict-legacy-grants-migration'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test, type TestingModule } from '@nestjs/testing'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { AgentAccountsService, type Person } from '../agent-accounts/agent-accounts.service'
import type { OpenAiClient, SignInAttempt } from '../agent-accounts/openai.client'
import { AgentConsole1798000000000 } from '../migrations/pre-deploy/1798000000000-agent-console-migration'
import { AddAgentAccountsAndStarts1798210800000 } from '../migrations/pre-deploy/1798210800000-add-agent-accounts-and-starts-migration'
import { ConfigService } from '@nestjs/config'
import { configuration } from '../config/configuration'
import { TypedConfigService } from '../config/typed-config.service'
import { ApiKey } from '../api-key/api-key.entity'
import { apiKeyValidationCacheKey } from '../common/utils/api-key'
import { CustomNamingStrategy } from '../common/utils/naming-strategy.util'
import { Organization } from '../organization/entities/organization.entity'
import { OrganizationInvitation } from '../organization/entities/organization-invitation.entity'
import { OrganizationRole } from '../organization/entities/organization-role.entity'
import { OrganizationUser } from '../organization/entities/organization-user.entity'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { UserEvents } from './constants/user-events.constant'
import { LinkedIdentityService } from './linked-identity.service'
import { User } from './user.entity'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `linked_identity_${process.pid}_${randomUUID().replaceAll('-', '')}`

const PRIMARY = 'auth0|primary'
const SOCIAL = 'google-oauth2|103'

describeIfDatabase('LinkedIdentityService.adopt (integration, real Postgres)', () => {
  let dataSource: DataSource
  let service: LinkedIdentityService
  let events: EventEmitter2
  let listeners: TestingModule
  let accounts: AgentAccountsService
  const openai = {
    models: async () => ['gpt'],
    signInUrl: (_attempt: SignInAttempt, state: string) => state,
    exchange: async () => ({ access: 'access', refresh: 'refresh', idToken: 'id', subject: 'ada', expiresIn: 3600 }),
    revoke: jest.fn<Promise<boolean>, [clientId: string, refresh: string]>(async () => true),
  }
  // The API key cache, which ApiKeyStrategy fills and adopt prunes.
  const cache = new Map<string, string>()
  const redis = {
    del: jest.fn(async (...keys: string[]) => keys.filter((key) => cache.delete(key)).length),
    eval: jest.fn(async () => 1),
  }

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [User, Organization, OrganizationInvitation, OrganizationRole, OrganizationUser, ApiKey],
      namingStrategy: new CustomNamingStrategy(),
      synchronize: false,
      extra: { options: `-c search_path=${schemaName},public`, application_name: schemaName },
    }).initialize()
    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    await dataSource.synchronize()
    await dataSource.query('CREATE TABLE box (id varchar PRIMARY KEY)')
    const runner = dataSource.createQueryRunner()
    await new AgentConsole1798000000000().up(runner)
    await new AddAgentAccountsAndStarts1798210800000().up(runner)
    await runner.release()
    const settings: Record<string, string> = {
      'agentAccounts.encryptionKeys': randomBytes(32).toString('base64'),
      'agentAccounts.openaiRedirectUri': 'http://127.0.0.1:3000/callback',
      'agentAccounts.openaiClientId': 'client',
    }
    const read = (name: string) => settings[name]
    accounts = new AgentAccountsService(
      dataSource,
      { get: read, getOrThrow: read } as unknown as TypedConfigService,
      openai as unknown as OpenAiClient,
    )
    // Registers the listeners as production does.
    listeners = await Test.createTestingModule({
      imports: [EventEmitterModule.forRoot()],
      providers: [{ provide: AgentAccountsService, useValue: accounts }],
    }).compile()
    await listeners.init()
    events = listeners.get(EventEmitter2)
    service = new LinkedIdentityService(dataSource, redis as unknown as Redis, events)
  })

  afterAll(async () => {
    await listeners?.close()
    if (!dataSource?.isInitialized) return
    try {
      await dataSource.query(`DROP SCHEMA IF EXISTS "${schemaName}" CASCADE`)
    } finally {
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    cache.clear()
    redis.del.mockClear()
    redis.eval.mockClear()
    openai.revoke.mockClear()
    for (const table of ['box', 'api_key', 'organization_role_assignment', 'organization_user', 'organization_role']) {
      await dataSource.query(`DELETE FROM "${table}"`)
    }
    await dataSource.query(`DELETE FROM "organization"`)
    await dataSource.query(`DELETE FROM "user"`)
  })

  async function user(id: string, name = id) {
    await dataSource.getRepository(User).insert({
      id,
      name,
      email: 'ada@example.com',
      emailVerified: true,
      publicKeys: [],
    })
  }

  async function organization(createdBy: string, name: string): Promise<string> {
    const saved = await dataSource.getRepository(Organization).save({ name, createdBy })
    return saved.id
  }

  async function member(organizationId: string, userId: string, role: OrganizationMemberRole, isDefault: boolean) {
    await dataSource.getRepository(OrganizationUser).insert({
      organizationId,
      userId,
      role,
      isDefaultForUser: isDefault,
    })
  }

  async function role(organizationId: string, name: string): Promise<string> {
    const saved = await dataSource.getRepository(OrganizationRole).save({
      name,
      description: name,
      permissions: [],
      organizationId,
    })
    return saved.id
  }

  async function assign(organizationId: string, userId: string, roleId: string) {
    await dataSource.query(
      `INSERT INTO "organization_role_assignment" ("organizationId", "userId", "roleId") VALUES ($1, $2, $3)`,
      [organizationId, userId, roleId],
    )
  }

  async function apiKey(
    organizationId: string,
    userId: string,
    name: string,
    permissions: string[] = [],
  ): Promise<string> {
    const keyHash = randomUUID()
    await dataSource.getRepository(ApiKey).insert({
      organizationId,
      userId,
      name,
      keyHash,
      permissions: permissions as ApiKey['permissions'],
      createdAt: new Date(),
    })
    return keyHash
  }

  function realRedis() {
    return new Redis({
      host: process.env.REDIS_HOST ?? '127.0.0.1',
      port: Number(process.env.REDIS_PORT ?? 6379),
      keyPrefix: schemaName + ':',
      lazyConnect: true,
      maxRetriesPerRequest: 0,
      commandTimeout: 1000,
    })
  }

  function membershipsOf(userId: string): Promise<OrganizationUser[]> {
    return dataSource.getRepository(OrganizationUser).find({ where: { userId }, order: { createdAt: 'ASC' } })
  }

  async function assignmentsOf(userId: string): Promise<string[]> {
    const rows: { roleId: string }[] = await dataSource.query(
      `SELECT "roleId" FROM "organization_role_assignment" WHERE "userId" = $1 ORDER BY "roleId"`,
      [userId],
    )
    return rows.map((row) => row.roleId)
  }

  it('announces only a committed creator change after clearing cached analytics consent', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const org = await organization(SOCIAL, 'Example')
    const shared = await organization(PRIMARY, 'Shared')
    await member(shared, SOCIAL, OrganizationMemberRole.MEMBER, false)
    const client = realRedis()
    const creatorKey = analyticsConsentCacheKey('creator', org)
    const changed = jest.fn(() =>
      Promise.all([client.get(creatorKey), dataSource.getRepository(Organization).findOneByOrFail({ id: org })]),
    )
    const runner = dataSource.createQueryRunner()
    const migration = new ProductAnalyticsConsent1795420800000()
    try {
      await client.connect()
      await migration.up(runner)
      await new AddRecordingPreference1797800000000().up(runner)
      await new RestrictLegacyGrants1797868800000().up(runner)
      const consent = new AnalyticsConsentService(
        dataSource,
        client,
        new TypedConfigService(new ConfigService(configuration)),
      )
      await consent.decide(SOCIAL, true)
      await consent.decide(PRIMARY, false)
      await delay(3)
      const subjects = { users: [], organizations: [org] }
      const send = jest.fn(async () => {})
      expect(await consent.dispatch(subjects, new Date(), send)).toBe(true)
      expect(await client.get(creatorKey)).toBe(SOCIAL)
      const linker = new LinkedIdentityService(dataSource, client, events)
      events.on('organization.creator.changed', changed)
      await linker.adopt(PRIMARY, SOCIAL)
      expect(changed.mock.calls).toEqual([[{ organizationId: org, userId: PRIMARY }]])
      await expect(changed.mock.results[0].value).resolves.toEqual([
        null,
        expect.objectContaining({ createdBy: PRIMARY }),
      ])
      expect(await consent.dispatch(subjects, new Date(), send)).toBe(false)
      expect(send).toHaveBeenCalledTimes(1)
      await linker.adopt(PRIMARY, SOCIAL)
      expect(changed).toHaveBeenCalledTimes(1)
    } finally {
      events.off('organization.creator.changed', changed)
      client.disconnect()
      await migration.down(runner)
      await runner.release()
    }
  })

  it('does nothing for a social identity BoxLite never saw', async () => {
    await user(PRIMARY)

    await service.adopt(PRIMARY, SOCIAL)

    expect(await dataSource.getRepository(User).count()).toBe(1)
  })

  it('gives a brand-new primary the social account and its organization as the only default', async () => {
    await user(SOCIAL, 'Ada Lovelace')
    const org = await organization(SOCIAL, 'Ada’s organization')
    await member(org, SOCIAL, OrganizationMemberRole.OWNER, true)
    await apiKey(org, SOCIAL, 'ci')

    await service.adopt(PRIMARY, SOCIAL)

    const primary = await dataSource.getRepository(User).findOneByOrFail({ id: PRIMARY })
    expect(primary).toMatchObject({ name: 'Ada Lovelace', email: 'ada@example.com', emailVerified: true })
    // The requirement for a first-time social login: exactly one organization,
    // and it is the one the person has been using.
    expect(await membershipsOf(PRIMARY)).toEqual([
      expect.objectContaining({ organizationId: org, role: OrganizationMemberRole.OWNER, isDefaultForUser: true }),
    ])
    expect(await dataSource.getRepository(Organization).count()).toBe(1)
    expect(await dataSource.getRepository(ApiKey).findOneByOrFail({ name: 'ci' })).toMatchObject({ userId: PRIMARY })
    expect(await dataSource.getRepository(Organization).findOneByOrFail({ id: org })).toMatchObject({
      createdBy: PRIMARY,
    })
  })

  it('keeps an existing primary’s default and adds the social organization beside it', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const own = await organization(PRIMARY, 'password org')
    const social = await organization(SOCIAL, 'social org')
    await member(own, PRIMARY, OrganizationMemberRole.OWNER, true)
    await member(social, SOCIAL, OrganizationMemberRole.OWNER, true)

    await service.adopt(PRIMARY, SOCIAL)

    const memberships = await membershipsOf(PRIMARY)
    expect(memberships).toHaveLength(2)
    expect(memberships.filter((row) => row.isDefaultForUser).map((row) => row.organizationId)).toEqual([own])
    expect(memberships.find((row) => row.organizationId === social)).toMatchObject({
      role: OrganizationMemberRole.OWNER,
      isDefaultForUser: false,
    })
    expect(await membershipsOf(SOCIAL)).toEqual([])
  })

  it('preserves an existing account whose email domain is disposable when linking identities', async () => {
    await user(SOCIAL, 'Existing User')
    await dataSource.getRepository(User).update(SOCIAL, { email: 'existing@mailinator.com' })
    const org = await organization(SOCIAL, 'Existing organization')
    await member(org, SOCIAL, OrganizationMemberRole.OWNER, true)

    await service.adopt(PRIMARY, SOCIAL)

    expect(await dataSource.getRepository(User).findOneByOrFail({ id: PRIMARY })).toMatchObject({
      email: 'existing@mailinator.com',
    })
    expect(await membershipsOf(PRIMARY)).toEqual([
      expect.objectContaining({ organizationId: org, isDefaultForUser: true }),
    ])
    expect(await dataSource.getRepository(Organization).count()).toBe(1)
  })

  it('merges a shared organization into one membership, keeping the stronger role and every assignment', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const shared = await organization(SOCIAL, 'shared')
    await member(shared, PRIMARY, OrganizationMemberRole.MEMBER, false)
    await member(shared, SOCIAL, OrganizationMemberRole.OWNER, false)
    const viewer = await role(shared, 'viewer')
    const deployer = await role(shared, 'deployer')
    await assign(shared, PRIMARY, viewer)
    await assign(shared, SOCIAL, viewer)
    await assign(shared, SOCIAL, deployer)

    await service.adopt(PRIMARY, SOCIAL)

    expect(await membershipsOf(PRIMARY)).toEqual([
      expect.objectContaining({ organizationId: shared, role: OrganizationMemberRole.OWNER }),
    ])
    expect(await assignmentsOf(PRIMARY)).toEqual([viewer, deployer].sort())
    expect(await assignmentsOf(SOCIAL)).toEqual([])
  })

  it('keeps both keys when the two accounts named one the same in a shared organization', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const shared = await organization(PRIMARY, 'shared')
    await member(shared, PRIMARY, OrganizationMemberRole.OWNER, true)
    await member(shared, SOCIAL, OrganizationMemberRole.MEMBER, true)
    await apiKey(shared, PRIMARY, 'ci')
    await apiKey(shared, SOCIAL, 'ci')

    await service.adopt(PRIMARY, SOCIAL)

    const names = (await dataSource.getRepository(ApiKey).find({ where: { userId: PRIMARY } })).map((key) => key.name)
    expect(names.sort()).toEqual(['ci', 'ci (google-oauth2)'])
  })

  it('numbers the suffix when the primary already holds the suffixed name', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const shared = await organization(PRIMARY, 'shared')
    await member(shared, PRIMARY, OrganizationMemberRole.OWNER, true)
    await member(shared, SOCIAL, OrganizationMemberRole.MEMBER, true)
    await apiKey(shared, PRIMARY, 'ci')
    await apiKey(shared, PRIMARY, 'ci (google-oauth2)')
    await apiKey(shared, SOCIAL, 'ci')

    await service.adopt(PRIMARY, SOCIAL)

    const names = (await dataSource.getRepository(ApiKey).find({ where: { userId: PRIMARY } })).map((key) => key.name)
    expect(names.sort()).toEqual(['ci', 'ci (google-oauth2 2)', 'ci (google-oauth2)'])
  })

  it('keeps two moved keys apart when one is renamed onto the name of the other', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const shared = await organization(PRIMARY, 'shared')
    await member(shared, PRIMARY, OrganizationMemberRole.OWNER, true)
    await member(shared, SOCIAL, OrganizationMemberRole.MEMBER, true)
    await apiKey(shared, PRIMARY, 'ci')
    await apiKey(shared, SOCIAL, 'ci')
    await apiKey(shared, SOCIAL, 'ci (google-oauth2)')

    await service.adopt(PRIMARY, SOCIAL)

    const names = (await dataSource.getRepository(ApiKey).find({ where: { userId: PRIMARY } })).map((key) => key.name)
    expect(names.sort()).toEqual(['ci', 'ci (google-oauth2 2)', 'ci (google-oauth2)'])
  })

  // The reseed runs in one EVAL with the drop, fenced on the entry's owner: a
  // stale fill (or the pre-move cache) still owned by the folded account is
  // replaced by the bare entry, and the primary's own key — whose entry the
  // move never touches — keeps whatever the cache holds.
  it('replaces a folded-owner entry with the bare reseed and leaves other keys alone', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const shared = await organization(PRIMARY, 'shared')
    await member(shared, PRIMARY, OrganizationMemberRole.OWNER, true)
    await member(shared, SOCIAL, OrganizationMemberRole.MEMBER, true)
    const own = await apiKey(shared, PRIMARY, 'ci')
    const moved = await apiKey(shared, SOCIAL, 'deploy', ['write:boxes'])
    const client = realRedis()
    try {
      await client.connect()
      const ownEntry = JSON.stringify({ userId: SOCIAL })
      const staleEntry = JSON.stringify({
        apiKey: { userId: SOCIAL, permissions: ['write:boxes'] },
        user: { userId: SOCIAL, role: 'user', email: 'ada@example.com' },
      })
      await client.set(apiKeyValidationCacheKey(own), ownEntry)
      await client.set(apiKeyValidationCacheKey(moved), staleEntry)

      await new LinkedIdentityService(dataSource, client, events).adopt(PRIMARY, SOCIAL)

      expect(await client.get(apiKeyValidationCacheKey(own))).toBe(ownEntry)
      const reseededJson = await client.get(apiKeyValidationCacheKey(moved))
      expect(reseededJson).not.toBeNull()
      const reseeded = JSON.parse(reseededJson as string)
      expect(reseeded.user).toBeUndefined()
      expect(reseeded.userId).toBe(PRIMARY)
      // The moved key's permissions must survive as a real array: the entity
      // load applies the column transformer, while a raw read of the enum[]
      // column hands back the stored `"{write:boxes}"` string, which the
      // strategy's permission mapping dereferences as an array — a TypeError
      // that turned every authentication of a moved key into a 401 for the
      // entry's whole lifetime.
      expect(Array.isArray(reseeded.permissions)).toBe(true)
      expect(reseeded.permissions).toEqual(['write:boxes'])
    } finally {
      client.disconnect()
    }
  }, 20_000)

  // A fill that resolved the owner after the move committed outranks the
  // reseed: overwriting it with the bare entry would only cost another owner
  // lookup, and clobbering it could drop a fresher answer.
  it('keeps the fresh entry a post-move fill upgraded to over the reseed', async () => {
    await user(PRIMARY)
    await user(SOCIAL)
    const org = await organization(SOCIAL, 'social org')
    await member(org, SOCIAL, OrganizationMemberRole.OWNER, true)
    const keyHash = await apiKey(org, SOCIAL, 'ci')
    const client = realRedis()
    try {
      await client.connect()
      const fresh = JSON.stringify({
        apiKey: { userId: PRIMARY, permissions: ['write:boxes'] },
        user: { userId: PRIMARY, role: 'user', email: 'ada@example.com' },
      })
      await client.set(apiKeyValidationCacheKey(keyHash), fresh)

      await new LinkedIdentityService(dataSource, client, events).adopt(PRIMARY, SOCIAL)

      expect(await client.get(apiKeyValidationCacheKey(keyHash))).toBe(fresh)
    } finally {
      client.disconnect()
    }
  }, 20_000)

  it('keeps the move when the cache cannot be reached', async () => {
    await user(SOCIAL)
    const org = await organization(SOCIAL, 'social org')
    await member(org, SOCIAL, OrganizationMemberRole.OWNER, true)
    await apiKey(org, SOCIAL, 'ci')
    redis.del.mockRejectedValueOnce(new Error('connection lost'))

    const changed = jest.fn()
    events.on('organization.creator.changed', changed)
    try {
      await service.adopt(PRIMARY, SOCIAL)
      expect(changed).not.toHaveBeenCalled()
    } finally {
      events.off('organization.creator.changed', changed)
    }

    expect(redis.del).toHaveBeenCalledTimes(1)
    expect(await dataSource.getRepository(ApiKey).findOneByOrFail({ name: 'ci' })).toMatchObject({ userId: PRIMARY })
  })

  describe('agent accounts', () => {
    let own: Person
    let shared: Person

    const connected = async () => {
      const rows: { user_id: string; provider: string }[] = await dataSource.query(
        'SELECT user_id, provider FROM agent_account ORDER BY user_id, provider',
      )
      return rows.map((row) => `${row.user_id} ${row.provider}`)
    }
    const boxKeys = async () =>
      (await dataSource.query('SELECT box_id FROM agent_model_key ORDER BY box_id')).map(
        (row: { box_id: string }) => row.box_id,
      )
    const keyFor = async (box: string, { organizationId, userId }: Person, provider: string) => {
      await dataSource.query('INSERT INTO box VALUES ($1)', [box])
      await dataSource.query(
        `INSERT INTO agent_model_key (box_id, key_hash, account_id)
         SELECT $1::text, $1::text, id FROM agent_account WHERE org_id = $2 AND user_id = $3 AND provider = $4`,
        [box, organizationId, userId, provider],
      )
    }

    beforeEach(async () => {
      for (const id of [PRIMARY, SOCIAL]) await user(id)
      own = { organizationId: await organization(SOCIAL, 'own'), userId: SOCIAL }
      shared = { organizationId: await organization(PRIMARY, 'shared'), userId: SOCIAL }
      await member(own.organizationId, SOCIAL, OrganizationMemberRole.OWNER, true)
      await member(shared.organizationId, SOCIAL, OrganizationMemberRole.MEMBER, false)
      await member(shared.organizationId, PRIMARY, OrganizationMemberRole.OWNER, true)
      await accounts.completeSignIn(own, { code: 'code', state: await accounts.startSignIn(own) })
      await accounts.connectKey(shared, 'openai', 'sk-social')
      await accounts.connectKey({ ...shared, userId: PRIMARY }, 'openai', 'sk-primary')
      await keyFor('box-own', own, 'chatgpt')
      await keyFor('box-shared', shared, 'openai')
      await keyFor('box-primary', { ...shared, userId: PRIMARY }, 'openai')
      // A sign-in that is still under way.
      await accounts.startSignIn(own)
    })

    it('removes the folded account’s in every organization, with their Box keys, and no one else’s', async () => {
      const hash = await apiKey(own.organizationId, SOCIAL, 'ci')

      await service.adopt(PRIMARY, SOCIAL)

      expect(await connected()).toEqual([`${PRIMARY} openai`])
      expect(await boxKeys()).toEqual(['box-primary'])
      expect(await dataSource.query('SELECT 1 FROM agent_account_attempt')).toEqual([])
      expect(await dataSource.getRepository(ApiKey).findOneBy({ keyHash: hash })).toMatchObject({ userId: PRIMARY })
      expect(openai.revoke.mock.calls).toEqual([[expect.objectContaining({ clientId: 'client' }), 'refresh']])
    })

    it('does not make the login wait for OpenAI', async () => {
      let answer: (ended: boolean) => void = () => {}
      openai.revoke.mockImplementationOnce(() => new Promise((resolve) => (answer = resolve)))

      const outcome = await Promise.race([service.adopt(PRIMARY, SOCIAL).then(() => 'linked'), delay(2000, 'waiting')])

      answer(true)
      expect(outcome).toBe('linked')
      expect(openai.revoke).toHaveBeenCalledTimes(1)
    })

    it('changes nothing when a listener fails', async () => {
      const fail = async () => Promise.reject(new Error('listener failed'))
      const changed = jest.fn()
      events.on('organization.creator.changed', changed)
      events.on(UserEvents.LINKED, fail)

      try {
        await expect(service.adopt(PRIMARY, SOCIAL)).rejects.toThrow('listener failed')
        expect(changed).not.toHaveBeenCalled()
      } finally {
        events.off('organization.creator.changed', changed)
        events.off(UserEvents.LINKED, fail)
      }

      expect(await connected()).toEqual([`${PRIMARY} openai`, `${SOCIAL} chatgpt`, `${SOCIAL} openai`])
      expect(await boxKeys()).toEqual(['box-own', 'box-primary', 'box-shared'])
      expect(await membershipsOf(SOCIAL)).toHaveLength(2)
      expect(openai.revoke).not.toHaveBeenCalled()
    })

    it('does not save an account that the folded person connects meanwhile', async () => {
      let attempt: Promise<string> | undefined
      const connect = async () => {
        attempt = accounts.connectKey(own, 'openai', 'sk-late').then(
          () => 'saved',
          (error) => error.message,
        )
        // Long enough for its save to reach the membership that is being moved.
        await Promise.race([attempt, delay(300)])
      }
      events.on(UserEvents.LINKED, connect)

      await service.adopt(PRIMARY, SOCIAL).finally(() => events.off(UserEvents.LINKED, connect))

      expect(await attempt).toBe('You are not a member of this organization any more.')
      expect(await connected()).toEqual([`${PRIMARY} openai`])
    })
  })

  it('moves nothing the second time', async () => {
    await user(SOCIAL)
    const org = await organization(SOCIAL, 'social org')
    await member(org, SOCIAL, OrganizationMemberRole.OWNER, true)

    await service.adopt(PRIMARY, SOCIAL)
    await service.adopt(PRIMARY, SOCIAL)

    expect(await membershipsOf(PRIMARY)).toHaveLength(1)
  })
})
