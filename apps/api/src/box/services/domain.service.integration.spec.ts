/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { NotFoundException } from '@nestjs/common'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test } from '@nestjs/testing'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { BoxEvents } from '../constants/box-events.constants'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Tunnel } from '../entities/tunnel.entity'
import { Domain } from '../entities/domain.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { DOMAIN_COUNT_LIMIT_CODE, DOMAIN_NOT_OWNED_CODE, SUBDOMAIN_TOO_SHORT_CODE } from '../errors/domain.error'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { AddAppDomainEnvironment1793780200000 } from '../../migrations/pre-deploy/1793780200000-add-app-domain-environment-migration'
import { AddDomain1792972800000 } from '../../migrations/pre-deploy/1792972800000-add-domain-migration'
import { AddCustomDomainConfig1793764800000 } from '../../migrations/pre-deploy/1793764800000-add-custom-domain-config-migration'
import { DomainService } from './domain.service'
import { RequestDrivenCustomDomains1794398400000 } from '../../migrations/pre-deploy/1794398400000-request-driven-custom-domains-migration'
import { CustomDomainService } from './custom-domain.service'
import { CustomDomainWorkflowService } from './custom-domain-workflow.service'
import { TunnelService } from './tunnel.service'
import { PreviewController } from '../controllers/preview.controller'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `domain_${process.pid}_${randomUUID().replaceAll('-', '')}`
const ORG = '00000000-0000-4000-8000-000000000001'
const OTHER_ORG = '00000000-0000-4000-8000-000000000002'
const APP_DOMAIN = 'app.boxlite.test'

function memoryRedis() {
  const values = new Map<string, string>()
  return {
    get: (key: string) => Promise.resolve(values.get(key) ?? null),
    setex: (key: string, _ttl: number, value: string) => Promise.resolve(void values.set(key, value)),
    del: (key: string) => Promise.resolve(Number(values.delete(key))),
  }
}

describeIfDatabase('DomainService (integration, real Postgres)', () => {
  let dataSource: DataSource
  let boxes: Repository<Box>
  let tunnels: TunnelService
  let service: DomainService
  let preview: PreviewController
  let ownsSchema = false
  let minLength = 5
  let customEnabled = false
  let rank: number
  const subscriptions = { read: jest.fn(), refresh: jest.fn() }

  const configService = {
    get: (key: string) =>
      key === 'customDomains.enabled'
        ? customEnabled
        : key === 'domain.appDomain' || key === 'domain.appHost'
          ? APP_DOMAIN
          : undefined,
    getOrThrow: (key: string) => {
      switch (key) {
        case 'domain.platformSubdomainMinLength':
          return minLength
        case 'proxy.domain':
          return 'proxy.boxlite.test'
        case 'proxy.protocol':
          return 'https'
        default:
          throw new Error(`unexpected config key ${key}`)
      }
    },
  }
  // Every box here sits in the default region, which has no proxy of its own.
  const regionService = { findOne: () => Promise.resolve(null) }

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [Box, BoxLastActivity, BoxMigration, Tunnel, Domain],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      extra: { options: `-c search_path=${schemaName},public` },
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    // The domain table comes from its migration, the schema production runs.
    // The organization table has just its id; the migration adds the limit.
    await dataSource.query(`DROP TABLE "${schemaName}"."domain"`)
    await dataSource.query(`CREATE TABLE "${schemaName}"."organization" ("id" uuid PRIMARY KEY)`)
    const runner = dataSource.createQueryRunner()
    try {
      await new AddDomain1792972800000().up(runner)
      await new AddCustomDomainConfig1793764800000().up(runner)
      await new AddAppDomainEnvironment1793780200000().up(runner)
      await new RequestDrivenCustomDomains1794398400000().up(runner)
    } finally {
      await runner.release()
    }
    boxes = dataSource.getRepository(Box)
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) {
      return
    }
    try {
      if (ownsSchema) {
        await dataSource.query(`DROP SCHEMA IF EXISTS "${schemaName}" CASCADE`)
      }
    } finally {
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    minLength = 5
    customEnabled = false
    await dataSource.query(`TRUNCATE custom_domain_config`)
    await dataSource.query(`DELETE FROM "${schemaName}"."domain"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."tunnel"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."organization"`)
    await dataSource.query(`INSERT INTO "${schemaName}"."organization" ("id") VALUES ($1), ($2)`, [ORG, OTHER_ORG])
    tunnels = new TunnelService(dataSource.getRepository(Tunnel), memoryRedis() as never)
    rank = 1000
    subscriptions.read
      .mockReset()
      .mockImplementation(async () => ({ status: 'active', rank, expiresAt: Date.now() + 60_000 }))
    subscriptions.refresh.mockReset().mockImplementation(async () => ({ rank, ...(await subscriptions.read()) }))
    service = new DomainService(dataSource, regionService as never, configService as never, subscriptions as never)
    preview = createPreview(tunnels)
  })

  it('admits only ready, subscribed custom bindings while preserving fields and targets on refusal', async () => {
    customEnabled = true
    rank = 2000
    subscriptions.read.mockResolvedValue({ status: 'unavailable', expiresAt: 0 })
    const box = await makeBox()
    await dataSource.getRepository(Domain).insert({ hostname: 'app.customer.com', kind: 'custom', organizationId: ORG })
    await expect(service.bind(box, 3000, 'app.customer.com')).rejects.toMatchObject({
      status: 409,
      response: { code: 'subscription_not_ready' },
    })
    subscriptions.read.mockResolvedValue({ status: 'required', expiresAt: Date.now() + 30_000 })
    await expect(service.bind(box, 3000, 'app.customer.com')).rejects.toMatchObject({
      status: 403,
      response: { code: 'subscription_required' },
    })
    subscriptions.read.mockResolvedValue({ status: 'active', rank: 2000, expiresAt: Date.now() + 86_400_000 })
    await expect(service.bind(box, 3000, 'app.customer.com')).rejects.toMatchObject({
      status: 409,
      response: { code: 'domain_not_ready' },
    })
    await prepareReady('app.customer.com')
    const target = { type: 'box', box: box.id, port: 3000 }
    await expect(service.bind(box, 3000, 'app.customer.com')).resolves.toEqual({
      hostname: 'app.customer.com',
      url: 'https://app.customer.com',
      target,
    })
    expect(await service.resolve('app.customer.com')).toEqual(target)
    await dataSource.query(`UPDATE custom_domain_config SET dns_valid_until = now() - interval '1 second'`)
    await dataSource.query(
      `UPDATE custom_domain_config SET certificate_valid_until = now() - interval '1 day', certificate_expires_at = now() - interval '1 day'`,
    )
    expect(await service.resolve('app.customer.com')).toEqual(target)
    await expect(service.bind(box, 3000, 'app.customer.com')).resolves.toMatchObject({ target })
    expect((await service.listHeld(ORG)).domains[0].target).toEqual(target)
    expect((await service.listHeld(ORG)).used).toBe(0)
    await service.unbind(ORG, 'app.customer.com')
    expect((await service.listHeld(ORG)).domains[0].target).toBeNull()
  })

  async function prepareReady(hostname: string) {
    rank = 2000
    const settings = { enabled: true, trafficHost: 'custom.platform.com' }
    const flowConfig = {
      get: (key: string) => (key === 'customDomains' ? settings : configService.get(key)),
      getOrThrow: (key: string) => (key === 'customDomains' ? settings : configService.getOrThrow(key)),
    }
    const provider = {
      reconcile: async (row, mode) => ({
        state: {
          ...row.provider_state,
          authorizationRecord: { name: `_acme.${hostname}`, type: 'CNAME', value: 'auth.test' },
          certificateSubmitted: mode !== 'prepare',
        },
        phase: mode === 'prepare' ? 'pending_certificate_dns' : 'ready',
        expires: '2030-01-01T00:00:00Z',
        cleaned: false,
      }),
    }
    const dns = {
      checkAll: async () => [{ record: 'ownership', status: 'passed' }],
      verifyTls: async () => '2030-01-01T00:00:00Z',
    }
    const flow = new CustomDomainWorkflowService(
      dataSource,
      flowConfig as never,
      subscriptions as never,
      dns as never,
      provider as never,
    )
    const custom = new CustomDomainService(dataSource, flowConfig as never, subscriptions as never, flow)
    const row = await custom.create(ORG, hostname)
    await custom.verify(ORG, row.id)
    return custom
  }

  it('suspends a custom Box route on rank downgrade and restores the retained target', async () => {
    customEnabled = true
    const box = await makeBox()
    const hostname = 'downgrade.customer.com'
    await prepareReady(hostname)
    const bound = await service.bind(box, 3000, hostname)
    rank = 1999
    expect(await service.resolve(hostname)).toBeNull()
    await expect(service.bind(box, 4000, hostname)).rejects.toMatchObject({
      status: 403,
      response: { code: 'subscription_required' },
    })
    expect((await service.listHeld(ORG)).domains[0].target).toEqual(bound.target)
    rank = 2000
    expect(await service.resolve(hostname)).toEqual(bound.target)
  })

  it('refreshes subscription on traffic without Dashboard activity and keeps the target across suspension', async () => {
    customEnabled = true
    const box = await makeBox()
    subscriptions.read.mockResolvedValue({ status: 'active', expiresAt: Date.now() + 60_000 })
    await prepareReady('expiry.customer.com')
    const bound = await service.bind(box, 3000, 'expiry.customer.com')
    subscriptions.read.mockResolvedValue({ status: 'required', expiresAt: Date.now() + 30_000 })
    expect(await service.resolve('expiry.customer.com')).toBeNull()
    await expect(service.bind(box, 4000, 'expiry.customer.com')).rejects.toMatchObject({ status: 403 })
    expect((await service.listHeld(ORG)).domains[0].target).toEqual(bound.target)
    subscriptions.read.mockResolvedValue({ status: 'active', expiresAt: Date.now() + 60_000 })
    expect(await service.resolve('expiry.customer.com')).toEqual(bound.target)
  })

  it('checks the authorization deadline after a binding waits for the organization lock', async () => {
    customEnabled = true
    const box = await makeBox()
    subscriptions.read.mockResolvedValue({ status: 'active', expiresAt: Date.now() + 60_000 })
    await prepareReady('expiry.customer.com')
    const bound = await service.bind(box, 3000, 'expiry.customer.com')
    const blocker = dataSource.createQueryRunner()
    await blocker.connect()
    await blocker.startTransaction()
    const [{ pid }] = await blocker.query(`SELECT pg_backend_pid() AS pid`)
    await blocker.query(`SELECT id FROM organization WHERE id = $1 FOR UPDATE`, [ORG])
    const expires = Date.now() + 1000
    subscriptions.read.mockResolvedValue({ status: 'active', rank: 2000, expiresAt: expires })
    const pending = service.bind(box, 4000, 'expiry.customer.com').then(
      () => null,
      (error) => error,
    )
    try {
      let waiting = false
      for (let i = 0; i < 100; i++) {
        const [row] = await dataSource.query(
          `SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1::int = ANY(pg_blocking_pids(pid))) AS waiting`,
          [pid],
        )
        if (row.waiting) {
          waiting = true
          break
        }
        await new Promise((resolve) => setTimeout(resolve, 5))
      }
      expect(waiting).toBe(true)
      await blocker.query(`SELECT pg_sleep(GREATEST(0, extract(epoch FROM ($1::timestamptz - clock_timestamp()))))`, [
        new Date(expires),
      ])
    } finally {
      await blocker.commitTransaction()
      await blocker.release()
    }
    expect(await pending).toMatchObject({ status: 409 })
    expect(await service.resolve('expiry.customer.com')).toBeNull()
    expect((await service.listHeld(ORG)).domains[0].target).toEqual(bound.target)
  })

  it('does not return a stale target when unbound during subscription refresh', async () => {
    customEnabled = true
    const box = await makeBox()
    subscriptions.read.mockResolvedValue({ status: 'active', expiresAt: Date.now() + 60_000 })
    await prepareReady('expiry.customer.com')
    await service.bind(box, 3000, 'expiry.customer.com')
    subscriptions.refresh.mockImplementationOnce(async () => {
      await service.unbind(ORG, 'expiry.customer.com')
      return { status: 'active', rank: 2000, expiresAt: Date.now() + 60_000 }
    })
    expect(await service.resolve('expiry.customer.com')).toBeNull()
  })

  it('keeps legacy custom rows closed when provider configuration is disabled', async () => {
    rank = 2000
    const box = await makeBox()
    await dataSource
      .getRepository(Domain)
      .insert({ hostname: 'app.customer.com', kind: 'custom', organizationId: ORG, boxId: box.id, port: 3000 })
    expect(await service.resolve('app.customer.com')).toBeNull()
    await expect(service.bind(box, 4000, 'app.customer.com')).rejects.toMatchObject({ status: 409 })
    await expect(service.bind(box, 4000, 'foreign.customer.com')).rejects.toMatchObject({ status: 404 })
  })

  function createPreview(tunnelService: TunnelService): PreviewController {
    return new PreviewController(
      null as never,
      null as never,
      null as never,
      tunnelService,
      null as never,
      null as never,
      null as never,
      service,
    )
  }

  async function makeBox(organizationId = ORG): Promise<Box> {
    const box = new Box('us', `domain-${randomUUID().slice(0, 8)}`)
    box.organizationId = organizationId
    box.osUser = 'boxlite'
    box.inboundEnabled = true
    // An idle timer makes preview activity extend the Box lifetime.
    box.autoStop = 900
    await boxes.insert(box)
    return box
  }

  function publicPreviewTarget(box: Box, port: number) {
    return { boxId: box.id, port, organizationId: box.organizationId, activityExtendsLifetime: true }
  }

  function heldNames(
    organizationId: string,
  ): Promise<{ hostname: string; box_id: string | null; port: number | null }[]> {
    return dataSource.query(
      `SELECT "hostname", "box_id", "port" FROM "${schemaName}"."domain"
       WHERE "organization_id" = $1 ORDER BY "hostname"`,
      [organizationId],
    )
  }

  it.each(['destroyed', 'destroy-requested', 'deleted'])(
    'review regression: refuses a stale Box lookup after %s',
    async (state) => {
      const box = await makeBox()
      const hostname = (await service.claim(ORG, 'stale-name')).hostname
      if (state === 'deleted') await boxes.delete(box.id)
      else if (state === 'destroyed') await boxes.update(box.id, { state: BoxState.DESTROYED })
      else await boxes.update(box.id, { desiredState: BoxDesiredState.DESTROYED, pending: true })

      await expect(service.bind(box, 3000, hostname)).rejects.toMatchObject({ status: 404 })
      await expect(service.resolve(hostname)).resolves.toBeNull()
    },
  )

  it('acquisition separation: bind refuses an unowned full hostname without allocating it', async () => {
    const box = await makeBox()
    await expect(service.bind(box, 3000, `unowned.${APP_DOMAIN}`)).rejects.toMatchObject({
      status: 404,
      response: { code: 'domain_not_owned', message: expect.stringContaining('Dashboard') },
    })
    expect(await heldNames(ORG)).toEqual([])
  })

  it('acquisition separation: bind refuses a short name without allocating it', async () => {
    const box = await makeBox()
    await expect(service.bind(box, 3000, 'shortname')).rejects.toMatchObject({ status: 400 })
    expect(await heldNames(ORG)).toEqual([])
  })

  it('claims an unbound full hostname and preserves its target on a repeated request', async () => {
    const box = await makeBox()
    await expect(service.claim(ORG, 'Demo1')).resolves.toEqual({
      hostname: `demo1.${APP_DOMAIN}`,
      url: `https://demo1.${APP_DOMAIN}`,
      target: null,
    })
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)
    minLength = 10
    await expect(service.claim(ORG, 'demo1')).resolves.toMatchObject({
      target: { type: 'box', box: box.id, port: 3000 },
    })
    expect(await heldNames(ORG)).toEqual([{ hostname: `demo1.${APP_DOMAIN}`, box_id: box.id, port: 3000 }])
    expect((await service.listHeld(ORG)).domainSuffix).toBe(APP_DOMAIN)
  })

  it('hostname contract: unbind selects the exact held hostname independently of the configured suffix', async () => {
    const box = await makeBox()
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)
    await dataSource.query(
      `INSERT INTO "domain" ("hostname", "kind", "organization_id", "box_id", "port") VALUES ($1, 'platform', $2, $3, 3000)`,
      ['demo1.other.example', ORG, box.id],
    )
    await expect(service.unbind(OTHER_ORG, 'demo1.other.example')).rejects.toMatchObject({ status: 404 })
    await expect(service.unbind(ORG, 'DEMO1.Other.Example.')).resolves.toBe('demo1.other.example')
    expect(await heldNames(ORG)).toEqual([
      { hostname: `demo1.${APP_DOMAIN}`, box_id: box.id, port: 3000 },
      { hostname: 'demo1.other.example', box_id: null, port: null },
    ])
  })

  it('typed target contract: migration stores App targets, rejects mixed shapes and preserves target lifecycles', async () => {
    const columns: { column_name: string }[] = await dataSource.query(
      `SELECT column_name FROM information_schema.columns WHERE table_schema = $1 AND table_name = 'domain'`,
      [schemaName],
    )
    expect(columns.map((column) => column.column_name)).toEqual(expect.arrayContaining(['target_type', 'app_id']))
    const box = await makeBox()
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)
    const insertApp = (type: string, app: string, boxId: string | null = null, port: number | null = null) =>
      dataSource.query(
        `INSERT INTO "domain" ("hostname", "kind", "organization_id", "target_type", "app_id", "box_id", "port")
         VALUES ('shop1.app.boxlite.test', 'platform', $1, $2, $3, $4, $5)`,
        [ORG, type, app, boxId, port],
      )
    for (const [type, app, boxId, port] of [
      ['unknown', 'shop', null, null],
      ['app', '', null, null],
      ['app', '   ', null, null],
      ['app', '\t\n', null, null],
      ['app', 'shop', box.id, 3000],
      ['app', 'shop', null, 3000],
      ['box', 'shop', box.id, 3000],
    ] as const) {
      await expect(insertApp(type, app, boxId, port)).rejects.toMatchObject({ code: '23514' })
    }
    await insertApp('app', box.id)
    await expect(service.resolve('shop1.app.boxlite.test')).resolves.toEqual({ type: 'app', app: box.id })
    expect((await service.listHeld(ORG)).domains).toEqual(
      expect.arrayContaining([
        {
          hostname: 'shop1.app.boxlite.test',
          kind: 'platform',
          url: 'https://shop1.app.boxlite.test',
          target: { type: 'app', app: box.id },
        },
      ]),
    )
    await expect(preview.resolveDomain('shop1.app.boxlite.test')).rejects.toBeInstanceOf(NotFoundException)
    await boxes.delete(box.id)
    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual({ type: 'box', box: box.id, port: 3000 })
    await expect(service.resolve('shop1.app.boxlite.test')).resolves.toEqual({ type: 'app', app: box.id })
    await service.unbind(ORG, 'shop1.app.boxlite.test')
    await expect(service.resolve('shop1.app.boxlite.test')).resolves.toBeNull()
    const replacement = await makeBox()
    await service.claim(replacement.organizationId, 'shop1')
    await service.bind(replacement, 8080, `shop1.${APP_DOMAIN}`)
    await expect(service.resolve('shop1.app.boxlite.test')).resolves.toEqual({
      type: 'box',
      box: replacement.id,
      port: 8080,
    })
    const [stored] = await dataSource.query(
      `SELECT target_type, app_id FROM "domain" WHERE hostname = 'shop1.app.boxlite.test'`,
    )
    expect(stored).toEqual({ target_type: 'box', app_id: null })
  })

  it('resolves the stored target independently of tunnel publication', async () => {
    const box = await makeBox()
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)
    const target = { type: 'box', box: box.id, port: 3000 }

    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual(target)

    await tunnels.prepare(box.id, 3000, false)
    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual(target)

    await tunnels.revoke(box.id, 3000)
    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual(target)
  })

  it('binds a name before its port is public, and admits preview once the port is declared', async () => {
    const box = await makeBox()
    await service.claim(ORG, 'demo1')

    await expect(service.bind(box, 3000, `demo1.${APP_DOMAIN}`)).resolves.toMatchObject({
      url: `https://demo1.${APP_DOMAIN}`,
    })

    await expect(tunnels.isPublicAccessAllowed(box.id, 3000)).resolves.toBe(false)
    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).rejects.toBeInstanceOf(NotFoundException)

    await tunnels.prepare(box.id, 3000)

    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).resolves.toEqual(publicPreviewTarget(box, 3000))
  })

  it('keeps a private tunnel private when a domain is bound to its port', async () => {
    const box = await makeBox()
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)
    const prepared = await tunnels.prepare(box.id, 3000, false)

    await expect(tunnels.access(box.id, 3000, prepared.token!)).resolves.toMatchObject({ isPublic: false })
    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).rejects.toBeInstanceOf(NotFoundException)

    await tunnels.revoke(box.id, 3000)
    await tunnels.prepare(box.id, 3000)
    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).resolves.toEqual(publicPreviewTarget(box, 3000))
  })

  it('only releases owned platform names with permission for their locked target, even after a downgrade', async () => {
    const box = await makeBox()
    const { hostname } = await service.claim(ORG, 'first1')
    const both = { box: true, app: true }
    await service.bind(box, 3000, hostname)
    await expect(service.deleteManaged(OTHER_ORG, hostname, both)).rejects.toMatchObject({ status: 404 })
    await expect(service.deleteManaged(ORG, hostname, { box: false, app: true })).rejects.toMatchObject({ status: 403 })
    expect(await service.resolve(hostname)).toMatchObject({ box: box.id })
    rank = 0
    await expect(service.listHeld(ORG)).resolves.toMatchObject({ used: 1, limit: 0, remaining: 0 })
    await service.deleteManaged(ORG, hostname, both)
    expect(await service.resolve(hostname)).toBeNull()
    await expect(service.deleteManaged(ORG, hostname, both)).rejects.toMatchObject({ status: 404 })
    rank = 1000
    await expect(service.listHeld(ORG)).resolves.toMatchObject({ remaining: 1 })
    await service.claim(OTHER_ORG, 'first1')
    await service.deleteManaged(OTHER_ORG, hostname, { app: true, box: false })
    await dataSource.getRepository(Domain).insert({ hostname, kind: 'custom', organizationId: ORG })
    await expect(service.deleteManaged(ORG, hostname, both)).rejects.toMatchObject({ status: 404 })
    await expect(service.owned(ORG, hostname)).resolves.toHaveProperty('hostname', hostname)
  })

  it('routes several names to one port', async () => {
    rank = 2000
    const box = await makeBox()
    await tunnels.prepare(box.id, 3000)

    await service.claim(box.organizationId, 'first1')
    await service.bind(box, 3000, `first1.${APP_DOMAIN}`)
    await service.claim(box.organizationId, 'second')
    await service.bind(box, 3000, `second.${APP_DOMAIN}`)

    await expect(preview.resolveDomain(`first1.${APP_DOMAIN}`)).resolves.toEqual(publicPreviewTarget(box, 3000))
    await expect(preview.resolveDomain(`second.${APP_DOMAIN}`)).resolves.toEqual(publicPreviewTarget(box, 3000))
    expect(await heldNames(ORG)).toEqual([
      { hostname: `first1.${APP_DOMAIN}`, box_id: box.id, port: 3000 },
      { hostname: `second.${APP_DOMAIN}`, box_id: box.id, port: 3000 },
    ])
  })

  it('repeats the same binding without a second name and keeps the count at one', async () => {
    const box = await makeBox()

    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)
    await expect(service.bind(box, 3000, `demo1.${APP_DOMAIN}`)).resolves.toMatchObject({
      url: `https://demo1.${APP_DOMAIN}`,
    })

    const held = await service.listHeld(ORG)
    expect(held).toMatchObject({ used: 1, limit: 1, remaining: 0, minLength: 5 })
    expect(held.domains).toEqual([
      {
        hostname: `demo1.${APP_DOMAIN}`,
        kind: 'platform',
        url: `https://demo1.${APP_DOMAIN}`,
        target: { type: 'box', box: box.id, port: 3000 },
      },
    ])
  })

  it('unbinds by name idempotently, keeps the name for the organization, and keeps the port public', async () => {
    const box = await makeBox()
    await tunnels.prepare(box.id, 3000)
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)

    await service.unbind(ORG, `demo1.${APP_DOMAIN}`)
    await service.unbind(ORG, `Demo1.${APP_DOMAIN}`)

    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toBeNull()
    await expect(tunnels.isPublicAccessAllowed(box.id, 3000)).resolves.toBe(true)
    expect(await heldNames(ORG)).toEqual([{ hostname: `demo1.${APP_DOMAIN}`, box_id: null, port: null }])
    expect((await service.listHeld(ORG)).used).toBe(1)
  })

  it('refuses to unbind a name the organization does not hold', async () => {
    const mine = await makeBox()
    await tunnels.prepare(mine.id, 3000)
    await service.claim(mine.organizationId, 'demo1')
    await service.bind(mine, 3000, `demo1.${APP_DOMAIN}`)

    await expect(service.unbind(OTHER_ORG, `demo1.${APP_DOMAIN}`)).rejects.toMatchObject({ status: 404 })
    await expect(service.unbind(ORG, `nobody.${APP_DOMAIN}`)).rejects.toMatchObject({ status: 404 })
    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual({ type: 'box', box: mine.id, port: 3000 })
  })

  it('lets the same organization rebind a released name to another box port, at full allowance', async () => {
    const first = await makeBox()
    const second = await makeBox()
    await tunnels.prepare(second.id, 8080)
    await service.claim(first.organizationId, 'demo1')
    await service.bind(first, 3000, `demo1.${APP_DOMAIN}`)
    await service.unbind(ORG, `demo1.${APP_DOMAIN}`)

    await expect(service.bind(second, 8080, `demo1.${APP_DOMAIN}`)).resolves.toMatchObject({
      url: `https://demo1.${APP_DOMAIN}`,
    })

    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual({ type: 'box', box: second.id, port: 8080 })
    expect((await service.listHeld(ORG)).used).toBe(1)
  })

  it('moves a name bound to another of the organization ports, at full allowance', async () => {
    const first = await makeBox()
    const second = await makeBox()
    await service.claim(first.organizationId, 'demo1')
    await service.bind(first, 3000, `demo1.${APP_DOMAIN}`)

    await expect(service.bind(second, 8080, `Demo1.${APP_DOMAIN}.`)).resolves.toMatchObject({
      hostname: `demo1.${APP_DOMAIN}`,
      target: { type: 'box', box: second.id, port: 8080 },
    })

    expect(await heldNames(ORG)).toEqual([{ hostname: `demo1.${APP_DOMAIN}`, box_id: second.id, port: 8080 }])
  })

  it('keeps a name from every other organization, bound or released', async () => {
    const mine = await makeBox()
    const theirs = await makeBox(OTHER_ORG)
    await service.claim(mine.organizationId, 'demo1')
    await service.bind(mine, 3000, `demo1.${APP_DOMAIN}`)

    await expect(service.bind(theirs, 3000, `demo1.${APP_DOMAIN}`)).rejects.toMatchObject({
      status: 404,
      response: { code: DOMAIN_NOT_OWNED_CODE },
    })
    await service.unbind(ORG, `demo1.${APP_DOMAIN}`)
    await expect(service.bind(theirs, 3000, `demo1.${APP_DOMAIN}`)).rejects.toMatchObject({ status: 404 })

    expect(await heldNames(OTHER_ORG)).toEqual([])
  })

  it('refuses a new name once the allowance is used, and keeps the existing binding', async () => {
    const box = await makeBox()
    await service.claim(box.organizationId, 'first1')
    await service.bind(box, 3000, `first1.${APP_DOMAIN}`)

    await expect(service.claim(ORG, 'second')).rejects.toMatchObject({
      status: 400,
      response: { code: DOMAIN_COUNT_LIMIT_CODE },
    })
    expect(await heldNames(ORG)).toEqual([{ hostname: `first1.${APP_DOMAIN}`, box_id: box.id, port: 3000 }])
  })

  it('applies the minimum length to new names only', async () => {
    const box = await makeBox()
    minLength = 2
    await service.claim(box.organizationId, 'ab')
    await service.bind(box, 3000, `ab.${APP_DOMAIN}`)
    await service.unbind(ORG, `ab.${APP_DOMAIN}`)
    minLength = 5

    await expect(service.bind(box, 3000, `ab.${APP_DOMAIN}`)).resolves.toMatchObject({
      url: `https://ab.${APP_DOMAIN}`,
    })
    rank = 2000
    await expect(service.claim(ORG, 'cd')).rejects.toMatchObject({
      status: 400,
      response: { code: SUBDOMAIN_TOO_SHORT_CODE },
    })
  })

  it('admits only as many new names as the allowance, under concurrent claims', async () => {
    rank = 2000

    const outcomes = await Promise.allSettled([
      service.claim(ORG, 'name-one'),
      service.claim(ORG, 'name-two'),
      service.claim(ORG, 'name-three'),
      service.claim(ORG, 'name-four'),
      service.claim(ORG, 'name-five'),
      service.claim(ORG, 'name-six'),
    ])

    const fulfilled = outcomes.filter((outcome) => outcome.status === 'fulfilled')
    const rejected = outcomes.filter((outcome) => outcome.status === 'rejected') as PromiseRejectedResult[]
    expect(fulfilled).toHaveLength(5)
    expect(rejected).toHaveLength(1)
    expect(rejected[0].reason).toMatchObject({ response: { code: DOMAIN_COUNT_LIMIT_CODE } })
    expect(await heldNames(ORG)).toHaveLength(5)
  })

  it('custom allowance: excludes custom rows when concurrent platform names consume the last slot', async () => {
    rank = 1000
    await dataSource.getRepository(Domain).insert({
      hostname: 'app.customer.example',
      kind: 'custom',
      organizationId: ORG,
    })

    const outcomes = await Promise.allSettled([service.claim(ORG, 'first-name'), service.claim(ORG, 'second-name')])

    expect(outcomes.filter((outcome) => outcome.status === 'fulfilled')).toHaveLength(1)
    const rejected = outcomes.filter((outcome) => outcome.status === 'rejected') as PromiseRejectedResult[]
    expect(rejected).toHaveLength(1)
    expect(rejected[0].reason).toMatchObject({ response: { code: DOMAIN_COUNT_LIMIT_CODE } })
    expect(await heldNames(ORG)).toHaveLength(2)
  })

  it.each([0, 1])('custom allowance: keeps custom rows in the list with platform limit %i', async (limit) => {
    rank = limit * 1000
    if (limit > 0) await service.claim(ORG, 'first-name')
    await dataSource.getRepository(Domain).insert([
      { hostname: 'app.customer.example', kind: 'custom', organizationId: ORG },
      { hostname: 'other.customer.example', kind: 'custom', organizationId: ORG },
    ])

    const held = await service.listHeld(ORG)

    expect(held).toMatchObject({ limit, used: limit, remaining: 0 })
    expect(held.domains).toHaveLength(limit + 2)
    expect(held.domains.find((domain) => domain.hostname === 'app.customer.example')).toEqual({
      hostname: 'app.customer.example',
      kind: 'custom',
      url: 'https://app.customer.example',
      target: null,
    })
  })

  it('gives a contested new name to exactly one organization', async () => {
    const outcomes = await Promise.allSettled([service.claim(ORG, 'demo1'), service.claim(OTHER_ORG, 'demo1')])

    expect(outcomes.filter((outcome) => outcome.status === 'fulfilled')).toHaveLength(1)
    expect(outcomes.filter((outcome) => outcome.status === 'rejected')).toHaveLength(1)
    const rows: { organization_id: string }[] = await dataSource.query(
      `SELECT "organization_id" FROM "${schemaName}"."domain"`,
    )
    expect(rows).toHaveLength(1)
  })

  it('keeps the binding through a revoke: the name answers nothing until the port is declared again', async () => {
    const box = await makeBox()
    await tunnels.prepare(box.id, 3000)
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)

    await tunnels.revoke(box.id, 3000)

    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).rejects.toBeInstanceOf(NotFoundException)
    expect(await heldNames(ORG)).toEqual([{ hostname: `demo1.${APP_DOMAIN}`, box_id: box.id, port: 3000 }])

    await tunnels.prepare(box.id, 3000)

    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).resolves.toEqual(publicPreviewTarget(box, 3000))
  })

  it('domain retention: a destroy event keeps every target until explicit unbind', async () => {
    rank = 2000
    const box = await makeBox()
    await tunnels.prepare(box.id, 3000)
    await service.claim(box.organizationId, 'name-one')
    await service.bind(box, 3000, `name-one.${APP_DOMAIN}`)
    await service.claim(box.organizationId, 'name-two')
    await service.bind(box, 8080, `name-two.${APP_DOMAIN}`)

    const moduleRef = await Test.createTestingModule({
      imports: [EventEmitterModule.forRoot()],
      providers: [{ provide: DomainService, useValue: service }],
    }).compile()
    try {
      await moduleRef.init()
      await boxes.update(box.id, Box.getSoftDeleteUpdate(box))
      const destroyedBox = await boxes.findOneByOrFail({ id: box.id })
      await moduleRef.get(EventEmitter2).emitAsync(BoxEvents.DESTROYED, new BoxDestroyedEvent(destroyedBox))
    } finally {
      await moduleRef.close()
    }

    expect(await heldNames(ORG)).toEqual([
      { hostname: `name-one.${APP_DOMAIN}`, box_id: box.id, port: 3000 },
      { hostname: `name-two.${APP_DOMAIN}`, box_id: box.id, port: 8080 },
    ])
    expect((await service.listHeld(ORG)).domains.map((domain) => domain.target)).toEqual([
      { type: 'box', box: box.id, port: 3000 },
      { type: 'box', box: box.id, port: 8080 },
    ])

    // The destroy event requests deletion; access checks use the actual state.
    // No access verdict has been cached before this state transition.
    await boxes.update(box.id, { state: BoxState.DESTROYED })
    await expect(service.resolve(`name-one.${APP_DOMAIN}`)).resolves.toEqual({ type: 'box', box: box.id, port: 3000 })
    await expect(preview.resolveDomain(`name-one.${APP_DOMAIN}`)).rejects.toBeInstanceOf(NotFoundException)

    await service.unbind(ORG, `name-one.${APP_DOMAIN}`)
    expect(await heldNames(ORG)).toEqual([
      { hostname: `name-one.${APP_DOMAIN}`, box_id: null, port: null },
      { hostname: `name-two.${APP_DOMAIN}`, box_id: box.id, port: 8080 },
    ])
    expect(await service.listHeld(ORG)).toMatchObject({ used: 2, limit: 5, remaining: 3 })
  })

  it('domain retention: deleting the Box row keeps its target until explicit rebind', async () => {
    const box = await makeBox()
    await tunnels.prepare(box.id, 3000)
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)

    await dataSource.query(`DELETE FROM "${schemaName}"."box" WHERE "id" = $1`, [box.id])

    expect(await heldNames(ORG)).toEqual([{ hostname: `demo1.${APP_DOMAIN}`, box_id: box.id, port: 3000 }])
    expect(await service.listHeld(ORG)).toMatchObject({
      used: 1,
      remaining: 0,
      domains: [
        {
          hostname: `demo1.${APP_DOMAIN}`,
          url: `https://demo1.${APP_DOMAIN}`,
          target: { type: 'box', box: box.id, port: 3000 },
        },
      ],
    })
    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual({ type: 'box', box: box.id, port: 3000 })
    await expect(preview.resolveDomain(`demo1.${APP_DOMAIN}`)).rejects.toBeInstanceOf(NotFoundException)

    const replacement = await makeBox()
    await expect(service.bind(replacement, 8080, `demo1.${APP_DOMAIN}`)).resolves.toMatchObject({
      target: { type: 'box', box: replacement.id, port: 8080 },
    })
    expect(await service.listHeld(ORG)).toMatchObject({ used: 1, remaining: 0 })
  })

  it('keeps the target but refuses preview when its box disables inbound access', async () => {
    const box = await makeBox()
    await tunnels.prepare(box.id, 3000)
    await service.claim(box.organizationId, 'demo1')
    await service.bind(box, 3000, `demo1.${APP_DOMAIN}`)

    await boxes.update(box.id, { inboundEnabled: false })
    // The access verdict is cached for 3 seconds by design; a fresh service
    // shares the database but not that cache.
    const fresh = createPreview(new TunnelService(dataSource.getRepository(Tunnel), memoryRedis() as never))
    await expect(service.resolve(`demo1.${APP_DOMAIN}`)).resolves.toEqual({ type: 'box', box: box.id, port: 3000 })
    await expect(fresh.resolveDomain(`demo1.${APP_DOMAIN}`)).rejects.toBeInstanceOf(NotFoundException)
  })
})
