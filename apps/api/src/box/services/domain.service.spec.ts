/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Box } from '../entities/box.entity'
import {
  DOMAIN_COUNT_LIMIT_CODE,
  DOMAIN_NOT_OWNED_CODE,
  PLATFORM_DOMAIN_NOT_CONFIGURED_CODE,
  REGION_NOT_SUPPORTED_CODE,
  SUBDOMAIN_TAKEN_CODE,
  SUBDOMAIN_TOO_SHORT_CODE,
} from '../errors/domain.error'
import { DomainService } from './domain.service'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { hasNoEffect } from '../../common/replay-no-effect'

const ORG = '00000000-0000-4000-8000-000000000001'
const OTHER_ORG = '00000000-0000-4000-8000-000000000002'

function makeBox(): Box {
  const box = new Box('us', 'demo-box')
  box.organizationId = ORG
  return box
}

/**
 * The manager replays canned answers for the statements `claim` issues, in
 * order: lock, held lookup, count, insert. Integration tests run the real
 * SQL; this pins the decisions between the statements.
 */
function makeService(
  options: {
    appDomain?: string
    minLength?: number
    rank?: number
    held?: {
      organizationId: string
      targetType?: string
      boxId?: string | null
      appId?: string | null
      port?: number | null
    } | null
    used?: number
    regionProxyUrl?: string | null
    upsertRows?: number
  } = {},
) {
  const query = jest.fn()
  const manager = {
    query,
    findOne: jest.fn((entity, lookup) =>
      Promise.resolve(entity === Box ? Object.assign(makeBox(), lookup.where) : (options.held ?? null)),
    ),
    count: jest.fn().mockResolvedValue(options.used ?? 0),
  }
  query.mockImplementation((sql: string) => {
    if (sql.includes('SET LOCAL lock_timeout')) return Promise.resolve([])
    if (sql.includes('FOR UPDATE')) return Promise.resolve([{ id: ORG }])
    if (sql.includes('INSERT INTO "domain"')) {
      return Promise.resolve(Array.from({ length: options.upsertRows ?? 1 }, () => ({ id: 'domain-1' })))
    }
    if (sql.startsWith('UPDATE "domain"')) return Promise.resolve([[], options.upsertRows ?? 1])
    return Promise.resolve([])
  })
  const dataSource = { transaction: jest.fn((work: (m: unknown) => Promise<unknown>) => work(manager)), query }
  const regionService = {
    findOne: jest
      .fn()
      .mockResolvedValue(options.regionProxyUrl === undefined ? null : { proxyUrl: options.regionProxyUrl }),
  }
  const config: Record<string, unknown> = {
    'domain.appDomain': 'appDomain' in options ? options.appDomain : 'app.boxlite.test',
    'domain.appHost': 'appDomain' in options ? options.appDomain : 'app.boxlite.test',
    'domain.platformSubdomainMinLength': options.minLength ?? 5,
    'proxy.domain': 'proxy.boxlite.test',
    'proxy.protocol': 'https',
  }
  const configService = {
    get: jest.fn((key: string) => config[key]),
    getOrThrow: jest.fn((key: string) => config[key]),
  }
  const subscriptions = {
    read: jest.fn().mockResolvedValue({ status: 'unavailable', expiresAt: 0 }),
    refresh: jest
      .fn()
      .mockResolvedValue({ status: 'active', rank: options.rank ?? 1000, expiresAt: Date.now() + 60_000 }),
  }
  const service = new DomainService(
    dataSource as never,
    regionService as never,
    configService as never,
    subscriptions as never,
  )
  return { service, manager, query, subscriptions }
}

describe('DomainService.parseSubdomain', () => {
  const { service } = makeService()

  it('lowercases a valid label', () => {
    expect(service.parseSubdomain(' Demo-App1 ')).toBe('demo-app1')
  })

  it.each(['', '-demo', 'demo-', 'de_mo', 'demo.app', 'a'.repeat(64), 'demo:443', 'https://demo'])(
    'rejects %j as malformed',
    (value) => {
      expect(() => service.parseSubdomain(value)).toThrow('Invalid subdomain')
    },
  )

  // `3000-abc.apps.example` would also parse as a legacy `<port>-<box>` host.
  it.each(['3000-abc', '1-x', 'www', 'api', 'proxy', 'boxes', 'volumes', 'checkpoints'])(
    'rejects %s as reserved',
    (value) => {
      expect(() => service.parseSubdomain(value)).toThrow('reserved')
    },
  )

  it('does not apply the minimum length: a held short name must stay bindable', () => {
    expect(service.parseSubdomain('ab')).toBe('ab')
  })
})

describe('DomainService.claim', () => {
  it('reserves the proxies collection but preserves an existing owner’s claim', async () => {
    await expect(makeService().service.claim(ORG, 'PROXIES')).rejects.toThrow('reserved')
    const { service, manager } = makeService({ held: { organizationId: ORG } })
    await expect(service.claim(ORG, 'proxies')).resolves.toMatchObject({ hostname: 'proxies.app.boxlite.test' })
    expect(manager.count).not.toHaveBeenCalled()
  })

  it.each([
    { status: 'active', expiresAt: Number.MAX_SAFE_INTEGER },
    { status: 'active', expiresAt: 0, rank: 2000 },
    { status: 'required', expiresAt: Number.MAX_SAFE_INTEGER, rank: 2000 },
    { status: 'unavailable', expiresAt: Number.MAX_SAFE_INTEGER },
  ])('grants no new names for $status without a current rank grant', async (grant) => {
    const { service, subscriptions } = makeService()
    subscriptions.refresh.mockResolvedValue(grant)
    await expect(service.claim(ORG, 'extra')).rejects.toMatchObject({ response: { code: DOMAIN_COUNT_LIMIT_CODE } })
  })

  it.each([
    [999, 0],
    [1000, 1],
    [1999, 1],
    [2000, 5],
    [2001, 5],
  ])('enforces rank %i at %i held domains', async (rank, limit) => {
    const { service, query } = makeService({ rank, used: limit })
    await expect(service.claim(ORG, 'extra')).rejects.toMatchObject({ response: { code: DOMAIN_COUNT_LIMIT_CODE } })
    query.mockResolvedValueOnce([{ id: ORG }]).mockResolvedValueOnce([])
    await expect(service.listHeld(ORG)).resolves.toMatchObject({ limit, remaining: limit })
    if (limit)
      await expect(makeService({ rank, used: limit - 1 }).service.claim(ORG, 'extra')).resolves.toHaveProperty(
        'hostname',
      )
  })

  it('requests a short name and returns an unbound full hostname', async () => {
    const { service, query } = makeService()
    await expect(service.claim(ORG, ' Demo1 ')).resolves.toEqual({
      hostname: 'demo1.app.boxlite.test',
      url: 'https://demo1.app.boxlite.test',
      target: null,
    })
    expect(query).toHaveBeenLastCalledWith(expect.stringContaining('DO NOTHING'), ['demo1.app.boxlite.test', ORG])
  })

  it('refuses claims when the platform domain is not configured', async () => {
    const { service, query } = makeService({ appDomain: undefined })
    await expect(service.claim(ORG, 'demo1')).rejects.toMatchObject({
      status: 400,
      response: { code: PLATFORM_DOMAIN_NOT_CONFIGURED_CODE },
    })
    expect(query).not.toHaveBeenCalled()
  })

  it('requires a short name rather than a full hostname', async () => {
    await expect(makeService().service.claim(ORG, 'demo1.app.boxlite.test')).rejects.toMatchObject({ status: 400 })
  })

  it('applies minimum length and quota only to new claims', async () => {
    await expect(makeService().service.claim(ORG, 'demo')).rejects.toMatchObject({
      response: { code: SUBDOMAIN_TOO_SHORT_CODE },
    })
    await expect(makeService({ used: 1 }).service.claim(ORG, 'demo1')).rejects.toMatchObject({
      response: { code: DOMAIN_COUNT_LIMIT_CODE },
    })
    const { service, manager } = makeService({
      used: 1,
      minLength: 10,
      held: { organizationId: ORG, targetType: 'box', boxId: 'mybox', appId: null, port: 3000 },
    })
    await expect(service.claim(ORG, 'demo1')).resolves.toMatchObject({
      target: { type: 'box', box: 'mybox', port: 3000 },
    })
    expect(manager.count).not.toHaveBeenCalled()
  })

  it('refuses a foreign claim and a lost cross-organization race', async () => {
    for (const options of [{ held: { organizationId: OTHER_ORG } }, { upsertRows: 0 }]) {
      await expect(makeService(options).service.claim(ORG, 'demo1')).rejects.toMatchObject({
        status: 409,
        response: { code: SUBDOMAIN_TAKEN_CODE },
      })
    }
  })

  it('custom allowance: lets an organization holding custom names claim its first platform name', async () => {
    const { service, manager } = makeService()
    const held = [{ organizationId: ORG, kind: 'custom' }]
    manager.count.mockImplementation(
      async (_entity, { where }) =>
        held.filter((row) => Object.entries(where).every(([key, value]) => row[key as keyof typeof row] === value))
          .length,
    )

    await expect(service.claim(ORG, 'first-name')).resolves.toMatchObject({ hostname: 'first-name.app.boxlite.test' })
  })
})

describe('DomainService.listHeld', () => {
  it.each([0, 1])('custom allowance: lists every held name but reports platform use for limit %i', async (limit) => {
    const { service, query } = makeService({ rank: limit ? 1000 : 0 })
    const unbound = { targetType: 'box', boxId: null, appId: null, port: null }
    const rows = [
      { ...unbound, hostname: 'app.customer.example', kind: 'custom' },
      ...(limit ? [{ ...unbound, hostname: 'first-name.app.boxlite.test', kind: 'platform' }] : []),
    ]
    query.mockResolvedValueOnce([{ id: ORG }]).mockResolvedValueOnce(rows)

    const held = await service.listHeld(ORG)

    expect(held).toMatchObject({ limit, used: limit, remaining: 0 })
    expect(held.domains).toHaveLength(limit + 1)
    expect(held.domains[0]).toEqual({
      hostname: 'app.customer.example',
      kind: 'custom',
      url: 'https://app.customer.example',
      target: null,
    })
    if (limit) expect(held.domains[1]).toMatchObject({ kind: 'platform' })
  })
})

describe('DomainService.bind', () => {
  it('rejects short bind and unbind inputs before any write', async () => {
    const { service, query } = makeService()
    await expect(service.bind(makeBox(), 3000, 'demo1')).rejects.toMatchObject({ status: 400 })
    await expect(service.unbind(ORG, 'demo1')).rejects.toMatchObject({ status: 400 })
    expect(query).not.toHaveBeenCalled()
  })

  it('refuses a box with its own regional proxy before writing', async () => {
    const { service, query } = makeService({ regionProxyUrl: 'https://proxy.eu.boxlite.test' })
    await expect(service.bind(makeBox(), 3000, 'demo1.app.boxlite.test')).rejects.toMatchObject({
      status: 400,
      response: { code: REGION_NOT_SUPPORTED_CODE },
    })
    expect(query.mock.calls.some(([sql]) => sql.startsWith('UPDATE'))).toBe(false)
  })

  it('refuses to bind a Box that has not cleared commercial admission', async () => {
    const { service, manager, query } = makeService()
    const pending = makeBox()
    pending.creationAdmission = BoxCreationAdmission.PENDING
    // The generic manager mock mints a fresh box per lookup; pin the re-read
    // under the lock to the pending row so the guard sees what production sees.
    manager.findOne.mockImplementation((entity: unknown, lookup: { where: object }) =>
      Promise.resolve(entity === Box ? Object.assign(pending, lookup.where) : null),
    )

    const refusal = await service.bind(pending, 3000, 'demo1.app.boxlite.test').catch((error: Error) => error)
    expect(refusal).toMatchObject({ status: 409 })
    // Refused before any domain row is touched.
    expect(query.mock.calls.some(([sql]) => sql.startsWith('UPDATE'))).toBe(false)
    // The keyed PUT route may retry once the Box is admitted.
    expect(hasNoEffect(refusal)).toBe(true)
  })

  it('updates only an owned full hostname, without inserting or applying claim rules', async () => {
    const { service, query, manager } = makeService({
      appDomain: undefined,
      used: 1,
      minLength: 10,
      regionProxyUrl: 'https://Proxy.BoxLite.test',
    })
    const box = makeBox()
    await expect(service.bind(box, 3000, ' DEMO1.Other.Example. ')).resolves.toEqual({
      hostname: 'demo1.other.example',
      url: 'https://demo1.other.example',
      target: { type: 'box', box: box.id, port: 3000 },
    })
    expect(query).toHaveBeenCalledTimes(5)
    expect(query).toHaveBeenCalledWith(expect.stringContaining('WHERE "hostname" = $1 AND "organization_id" = $2'), [
      'demo1.other.example',
      ORG,
      box.id,
      3000,
      false,
      null,
    ])
    expect(query.mock.calls[3][0]).toMatch(/^SELECT target_type/)
    expect(query.mock.calls[4][0]).toMatch(/^UPDATE/)
    expect(manager.count).not.toHaveBeenCalled()
  })

  it('directs missing or foreign owners to Dashboard without inserting', async () => {
    const { service, query } = makeService({ upsertRows: 0 })
    await expect(service.bind(makeBox(), 3000, 'demo1.app.boxlite.test')).rejects.toMatchObject({
      status: 404,
      response: { code: DOMAIN_NOT_OWNED_CODE, message: expect.stringContaining('Dashboard > Domains') },
    })
    expect(query).toHaveBeenCalledTimes(6)
  })

  it('refuses replacing a default App domain with a Box binding', async () => {
    const { service, query } = makeService()
    query.mockImplementation((sql: string) => {
      if (sql.startsWith('SELECT "id" FROM "organization"')) return Promise.resolve([{ id: ORG }])
      if (sql.startsWith('SELECT target_type'))
        return Promise.resolve([{ target_type: 'app', app_id: 'app-1', environment_id: 'env-main' }])
      if (sql.startsWith('SELECT public_url'))
        return Promise.resolve([{ public_url: 'https://demo1.app.boxlite.test' }])
      return Promise.resolve([])
    })
    await expect(service.bind(makeBox(), 3000, 'demo1.app.boxlite.test')).rejects.toMatchObject({
      status: 400,
      response: { code: 'app_domain_managed' },
    })
    expect(query.mock.calls.some(([sql]) => sql.startsWith('UPDATE'))).toBe(false)
  })
})

describe('DomainService.resolve', () => {
  it('returns the stored target with a numeric port and a normalized hostname', async () => {
    const { service, query } = makeService()
    query.mockResolvedValue([
      { kind: 'platform', organization_id: ORG, targetType: 'box', boxId: 'AbCdEf123456', appId: null, port: '3000' },
    ])

    await expect(service.resolve('Demo1.App.BoxLite.test')).resolves.toEqual({
      type: 'box',
      box: 'AbCdEf123456',
      port: 3000,
    })
    expect(query).toHaveBeenCalledWith(expect.any(String), ['demo1.app.boxlite.test', false, ORG, null])
  })

  it('returns null for an unknown or unbound name', async () => {
    const { service, query } = makeService()
    query.mockResolvedValue([])

    await expect(service.resolve('nobody.app.boxlite.test')).resolves.toBeNull()
  })
})
