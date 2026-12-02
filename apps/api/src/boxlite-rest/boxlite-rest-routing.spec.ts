/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { MODULE_METADATA, PATH_METADATA } from '@nestjs/common/constants'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { Reflector } from '@nestjs/core'
import { ConfigService } from '@nestjs/config'
import { TypedConfigService } from '../config/typed-config.service'
import { Test } from '@nestjs/testing'
import { HttpException, ValidationPipe, type INestApplication } from '@nestjs/common'
import type { AddressInfo } from 'net'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { BoxService } from '../box/services/box.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { BoxPreparingImageTimeoutError } from '../box/errors/box-preparing-image-timeout.error'
import { BoxProgressPhase } from '../box/enums/box-progress-phase.enum'
import { BoxState } from '../box/enums/box-state.enum'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { CheckpointRecoverService } from '../box/services/checkpoint-recover.service'
import { BoxliteBoxController } from './boxlite-box.controller'
import { BoxliteDomainController } from './boxlite-domain.controller'
import { DomainService } from '../box/services/domain.service'
import { BoxliteConfigController } from './boxlite-config.controller'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { BoxliteVolumeController } from './boxlite-volume.controller'
import { BoxliteImageController } from './boxlite-image.controller'
import { ImageCatalogService } from '../image/services/image-catalog.service'
import { BoxliteRegistryController } from './boxlite-registry.controller'
import { BoxliteRestModule } from './boxlite-rest.module'
import { BoxliteOutboundProxyController } from './boxlite-outbound-proxy.controller'
import { ProxyRegistryStore } from '../box/outbound-proxy/proxy-registry.store'
import { RegistriesService } from '../registry/services/registries.service'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { AUDIT_CONTEXT_KEY, AuditContext } from '../audit/decorators/audit.decorator'
import { RequestReplayPolicy } from './request-replay-policy'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: jest.fn(),
  fixRequestBody: jest.fn(),
}))
jest.mock('uuid', () => ({
  v4: jest.fn(() => 'mock-uuid'),
  validate: jest.fn(() => true),
}))

describe('BoxLite REST routing', () => {
  let app: INestApplication
  let updateInboundEnabled: jest.Mock
  let setOutboundNetwork: jest.Mock
  let getOutboundNetwork: jest.Mock
  let getOutboundStatus: jest.Mock

  async function startRoutingTestApp() {
    updateInboundEnabled = jest.fn((_boxId: string, inboundEnabled: boolean) => Promise.resolve({ inboundEnabled }))
    setOutboundNetwork = jest.fn((_id, policy) =>
      Promise.resolve({
        outboundEnabled: policy.mode === 'enabled',
        outboundAllowNet: policy.allow_net,
        outboundControl: { version: 1, revision: 'rev-b' },
      }),
    )
    getOutboundNetwork = jest.fn().mockResolvedValue({ revision: 'rev-a', policy: { mode: 'enabled', allow_net: [] } })
    getOutboundStatus = jest.fn().mockResolvedValue({ application_state: 'pending', pending_revision: 'rev-b' })
    await startApp(
      // The module's order, with the proxy controller's catch-all routes
      // present, so one that shadowed PUT network/inbound would fail below.
      [BoxliteConfigController, BoxliteBoxController, BoxliteProxyController],
      [
        {
          provide: TypedConfigService,
          useValue: new TypedConfigService(
            new ConfigService({
              checkpoint: { archivePrefix: 'gs://checkpoint-test/', enabled: true },
              volume: { filestoreInstances: { instances: [] } },
            }),
          ),
        },
        {
          provide: BoxService,
          useValue: {
            findInventory: jest.fn().mockResolvedValue([]),
            toBoxDtos: jest.fn().mockResolvedValue([]),
            updateInboundEnabled,
            setOutboundNetwork,
            getOutboundNetwork,
            getOutboundStatus,
          },
        },
        {
          provide: BoxStateWaiterService,
          useValue: {},
        },
        {
          provide: CommerceBoxLimitService,
          useValue: {},
        },
        {
          provide: CheckpointRecoverService,
          useValue: {},
        },
      ],
    )
  }

  async function startApp(controllers: any[], providers: any[], filter?: AllExceptionsFilter) {
    const moduleRef = await Test.createTestingModule({ controllers, providers: [RequestReplayPolicy, ...providers] })
      // The proxy controller is here only for its routes. Mock whatever it
      // injects, so a constructor dependency added later (#1723 added
      // TunnelService) cannot stop these routing tests from building.
      .useMocker(() => ({}))
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context: any) => {
          context.switchToHttp().getRequest().user = {
            organizationId: 'org-123',
            organization: { id: 'org-123' },
          }
          return true
        },
      })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()

    app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    // As main.ts validates every body, so a DTO's rules hold on its route here.
    app.useGlobalPipes(new ValidationPipe({ transform: true }))
    if (filter) app.useGlobalFilters(filter)
    await app.listen(0)
  }

  async function get(path: string): Promise<Response> {
    const address = app.getHttpServer().address() as AddressInfo
    return fetch(`http://127.0.0.1:${address.port}${path}`)
  }

  async function put(path: string, body: unknown, headers: Record<string, string> = {}): Promise<Response> {
    const address = app.getHttpServer().address() as AddressInfo
    return fetch(`http://127.0.0.1:${address.port}${path}`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json', ...headers },
      body: JSON.stringify(body),
    })
  }

  it('retains Cloud image wait metadata on an admitted proxy create', async () => {
    const boxId = 'admitted-box'
    const progress = { phase: BoxProgressPhase.PREPARING_IMAGE, retryAfterMs: 2500 }
    const create = jest.fn().mockResolvedValue({ id: boxId, state: BoxState.CREATING })
    const waitForStarted = jest
      .fn()
      .mockRejectedValue(new BoxPreparingImageTimeoutError('Image is preparing', progress, boxId))
    await startApp(
      [BoxliteBoxController],
      [
        { provide: BoxService, useValue: { create } },
        { provide: BoxStateWaiterService, useValue: { waitForStarted } },
        { provide: CommerceBoxLimitService, useValue: { resolveMaxCreatedBoxes: jest.fn() } },
      ],
      new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never),
    )

    const address = app.getHttpServer().address() as AddressInfo
    for (const network of [undefined, { outbound: { mode: 'enabled', proxy: null } }]) {
      const response = await fetch(`http://127.0.0.1:${address.port}/api/v1/boxes`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ image: 'alpine', network }),
      })
      expect(response.status).toBe(408)
      expect(response.headers.get('Retry-After')).toBe('3')
      const body = await response.json()
      expect(body).toMatchObject({ statusCode: 408, message: 'Image is preparing', boxId, progress })
      expect(body.code).toBe(network ? 'outbound_create_admitted' : undefined)
    }
    expect(create).toHaveBeenCalledTimes(2)
    expect(waitForStarted).toHaveBeenCalledTimes(2)
  })

  it.each([408, 422])('preserves the admitted Box ID when managed create returns %d', async (status) => {
    const boxId = 'admitted-proxy-box'
    const create = jest.fn().mockResolvedValue({ id: boxId, state: BoxState.CREATING })
    const waitForStarted = jest.fn().mockRejectedValue(new HttpException('Fixture wait outcome', status))
    await startApp(
      [BoxliteBoxController],
      [
        { provide: BoxService, useValue: { create } },
        { provide: BoxStateWaiterService, useValue: { waitForStarted } },
        { provide: CommerceBoxLimitService, useValue: { resolveMaxCreatedBoxes: jest.fn() } },
      ],
      new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never),
    )
    const address = app.getHttpServer().address() as AddressInfo
    const response = await fetch(`http://127.0.0.1:${address.port}/api/v1/boxes`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ image: 'alpine', network: { outbound: { mode: 'enabled', proxy: 'fixture-proxy' } } }),
    })
    expect(response.status).toBe(status)
    expect(await response.json()).toMatchObject({ code: 'outbound_create_admitted', boxId })
    expect(waitForStarted).toHaveBeenCalledWith(boxId, expect.any(String), 30)
    expect(create).toHaveBeenCalledTimes(1)
  })

  afterEach(async () => {
    await app?.close()
  })

  it('domain acquisition accepts a short name at canonical and organization routes, rejecting caller-supplied ownership', async () => {
    const claim = jest
      .fn()
      .mockResolvedValue({ hostname: 'demo1.apps.test', url: 'https://demo1.apps.test', target: null })
    await startApp(
      [BoxliteDomainController],
      [
        { provide: DomainService, useValue: { claim } },
        { provide: BoxService, useValue: {} },
      ],
    )
    const address = app.getHttpServer().address() as AddressInfo
    for (const prefix of ['', '/org-123']) {
      const url = `http://127.0.0.1:${address.port}/api/v1${prefix}/domains`
      const response = await fetch(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ name: 'demo1' }),
      })
      expect(response.status).toBe(201)
      expect(await response.json()).toMatchObject({ hostname: 'demo1.apps.test', target: null })
      const invalid = await fetch(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ name: 'demo1', organizationId: 'foreign' }),
      })
      expect(invalid.status).toBe(400)
    }
    expect(claim.mock.calls).toEqual([
      ['org-123', 'demo1'],
      ['org-123', 'demo1'],
    ])
  })

  it('hostname contract: actual controller order rejects reserved bare-label unbind without deleting a Box', async () => {
    const moduleSource = readFileSync(join(__dirname, 'boxlite-rest.module.ts'), 'utf8')
    const registered = moduleSource.match(/controllers:\s*\[([^\]]+)\]/)![1]
    const controllers = [BoxliteBoxController, BoxliteDomainController].sort(
      (left, right) => registered.indexOf(left.name) - registered.indexOf(right.name),
    )
    const destroy = jest.fn().mockResolvedValue(undefined)
    const query = jest.fn().mockResolvedValue([[], 1])
    const service = new DomainService(
      { query } as never,
      {} as never,
      {
        get: () => 'app.boxlite.test',
      } as never,
      {} as never,
    )
    await startApp(controllers, [
      { provide: BoxService, useValue: { destroy } },
      { provide: DomainService, useValue: service },
    ])
    const address = app.getHttpServer().address() as AddressInfo
    for (const prefix of ['', '/default']) {
      for (const label of ['boxes', 'images', 'volumes', 'domains', 'demo1']) {
        const response = await fetch(`http://127.0.0.1:${address.port}/api/v1${prefix}/domains/${label}/target`, {
          method: 'DELETE',
        })
        expect(response.status).toBe(400)
      }
    }
    expect(destroy).not.toHaveBeenCalled()
    expect(query).not.toHaveBeenCalled()
  })

  it('mounts box controllers at canonical and legacy default-prefix routes', () => {
    expect(Reflect.getMetadata(PATH_METADATA, BoxliteBoxController)).toEqual(['v1/boxes', 'v1/:prefix/boxes'])
    expect(Reflect.getMetadata(PATH_METADATA, BoxliteProxyController)).toEqual(['v1/boxes', 'v1/:prefix/boxes'])
    expect(Reflect.getMetadata(PATH_METADATA, BoxliteVolumeController)).toEqual(['v1/volumes', 'v1/:prefix/volumes'])
  })

  it('registers canonical and legacy default-prefix routes in the Nest HTTP router', async () => {
    await startRoutingTestApp()

    const canonical = await get('/api/v1/boxes')
    const legacy = await get('/api/v1/default/boxes')

    expect(canonical.status).toBe(200)
    expect(await canonical.json()).toEqual({ boxes: [] })
    expect(legacy.status).toBe(200)
    expect(await legacy.json()).toEqual({ boxes: [] })
  })

  it.each([
    ['/api/v1/boxes/box-1/network/inbound', 'enabled'],
    ['/api/v1/default/boxes/box-1/network/inbound', 'disabled'],
  ])('PUT %s sets inbound %s', async (path, mode) => {
    await startRoutingTestApp()

    const response = await put(path, { mode })

    expect(response.status).toBe(200)
    expect(await response.json()).toEqual({ mode })
    expect(updateInboundEnabled).toHaveBeenCalledWith('box-1', mode === 'enabled', 'org-123')
  })

  it('routes outbound replacements ahead of the proxy catch-all', async () => {
    await startRoutingTestApp()
    for (const path of ['/api/v1/boxes/box-1/network/outbound', '/api/v1/default/boxes/box-1/network/outbound']) {
      const response = await put(path, { mode: 'enabled' })
      expect(response.status).toBe(200)
      expect(await response.json()).toEqual({ mode: 'enabled', allow_net: [] })
      expect(setOutboundNetwork).toHaveBeenLastCalledWith(
        'box-1',
        { mode: 'enabled', allow_net: [] },
        'org-123',
        undefined,
      )
    }
  })

  it('reports a stored empty outbound allowlist as an empty list', async () => {
    await startRoutingTestApp()
    setOutboundNetwork.mockResolvedValueOnce({ outboundEnabled: false, outboundAllowNet: null })
    const response = await put('/api/v1/boxes/box-1/network/outbound', { mode: 'disabled' })
    expect(await response.json()).toEqual({ mode: 'disabled', allow_net: [] })
  })

  it('reads policy identity and status ahead of the proxy catch-all on both prefixes', async () => {
    await startRoutingTestApp()
    for (const prefix of ['/api/v1', '/api/v1/default']) {
      const response = await get(`${prefix}/boxes/box-1/network/outbound`)
      expect(response.status).toBe(200)
      expect(response.headers.get('etag')).toBe('"rev-a"')
      expect(await response.json()).toEqual({ mode: 'enabled', allow_net: [] })
      const status = await get(`${prefix}/boxes/box-1/network/outbound/status`)
      expect(status.status).toBe(200)
      expect(await status.json()).toEqual({ application_state: 'pending', pending_revision: 'rev-b' })
    }
    expect(getOutboundNetwork).toHaveBeenLastCalledWith('box-1', 'org-123')
    expect(getOutboundStatus).toHaveBeenLastCalledWith('box-1', 'org-123')
    expect(setOutboundNetwork).not.toHaveBeenCalled()
  })

  it.each([
    ['"rev-a"', true],
    ['"other", "rev-a"', true],
    ['*', true],
    ['W/"rev-a"', false],
    ['"rev-a", broken', 'invalid'],
    ['"rev-a",', true],
    ['', false],
    [', ,', false],
    ['"rev-a" trailing', 'invalid'],
    ['*, "rev-a"', 'invalid'],
    ['"unfinished', 'invalid'],
    ['"bad tag"', 'invalid'],
    ['W/"other", "rev-a"', true],
    ['"other"', false],
  ])('evaluates complete If-Match %s at the service boundary', async (header, match) => {
    await startRoutingTestApp()
    setOutboundNetwork.mockImplementation(async (_id, policy, _org, matches) => {
      if (!matches('rev-a')) throw new HttpException('Precondition failed', 412)
      return {
        outboundEnabled: true,
        outboundAllowNet: policy.allow_net,
        outboundControl: { version: 1, revision: 'rev-b' },
      }
    })
    const response = await put(
      '/api/v1/boxes/box-1/network/outbound',
      { mode: 'enabled' },
      { 'If-Match': header as string },
    )
    expect(response.status).toBe(match === 'invalid' ? 400 : match ? 200 : 412)
    if (match === 'invalid') expect(setOutboundNetwork).not.toHaveBeenCalled()
    if (match === true) expect(response.headers.get('etag')).toBe('"rev-b"')
  })

  it('rejects a public caller trying to choose an internal candidate', async () => {
    await startRoutingTestApp()
    const response = await put(
      '/api/v1/boxes/box-1/network/outbound',
      { mode: 'enabled' },
      { 'X-Boxlite-Outbound-Revision': 'chosen' },
    )
    expect(response.status).toBe(400)
    expect(setOutboundNetwork).not.toHaveBeenCalled()
  })

  it('audits only the outbound policy fields', () => {
    const audit = new Reflector().get<AuditContext>(
      AUDIT_CONTEXT_KEY,
      BoxliteBoxController.prototype.updateOutboundNetwork,
    )
    const recorded = audit.requestMetadata?.body?.({
      body: { mode: 'enabled', allow_net: ['a.com'], extra: 'x' },
    } as never)
    expect(recorded).toEqual({ mode: 'enabled', allow_net: ['a.com'] })
  })

  it.each([
    {},
    { mode: 'off' },
    { mode: 'enabled', allow_net: [''] },
    { mode: 'enabled', allow_net: ['a.com,b.com'] },
    { mode: 'disabled', allow_net: ['example.com'] },
    { mode: 'enabled', unknown: true },
  ])('rejects invalid outbound request %j', async (body) => {
    await startRoutingTestApp()
    const response = await put('/api/v1/boxes/box-1/network/outbound', body)
    expect(response.status).toBe(400)
    expect(setOutboundNetwork).not.toHaveBeenCalled()
  })

  it.each([
    ['an unknown mode', { mode: 'public' }],
    ['a missing mode', {}],
    ['an unknown field', { mode: 'enabled', public: true }],
    ['an inbound allowlist', { mode: 'enabled', allow_net: ['10.0.0.0/8'] }],
  ])('rejects %s before changing inbound access', async (_label, body) => {
    await startRoutingTestApp()

    const response = await put('/api/v1/boxes/box-1/network/inbound', body)

    expect(response.status).toBe(400)
    expect(updateInboundEnabled).not.toHaveBeenCalled()
  })

  // Clients call the inbound route, and send a per-exec user, only when the
  // server advertises it; otherwise they report "unsupported" instead of a
  // bare 404 or a command silently run as the box default user.
  it('advertises inbound updates and exec user overrides in /v1/config', async () => {
    await startRoutingTestApp()

    const response = await get('/api/v1/config')
    const body = await response.json()

    expect(body.capabilities.inbound_update_enabled).toBe(true)
    expect(body.capabilities.checkpoints_enabled).toBe(true)
    expect(body.capabilities.exec_user_enabled).toBe(true)
  })

  // An older API ignores isPublic and would publish the port, so clients
  // refuse private prepare unless /v1/config advertises it.
  it('advertises private tunnels in /v1/config', async () => {
    await startRoutingTestApp()

    const response = await get('/api/v1/config')

    expect((await response.json()).capabilities.private_tunnels_enabled).toBe(true)
  })

  it('answers image usage on its own route, with or without a routing prefix', async () => {
    const catalog = {
      usage: jest.fn().mockResolvedValue({ count: 1, limit: 20, knownBytes: 0 }),
      get: jest.fn(),
    }
    await startApp([BoxliteImageController], [{ provide: ImageCatalogService, useValue: catalog }])

    for (const path of ['/api/v1/images/usage', '/api/v1/default/images/usage']) {
      const response = await get(path)
      expect(response.status).toBe(200)
      expect(await response.json()).toEqual({ count: 1, limit: 20, known_bytes: 0 })
    }
    // Declared after `usage`, `:name` would have read "usage" as an image.
    expect(catalog.get).not.toHaveBeenCalled()
  })

  it('takes an encoded image name as one path parameter', async () => {
    const catalog = {
      get: jest
        .fn()
        .mockResolvedValue({ name: 'quay.io/acme/app', aliases: [], curated: false, versions: [], history: [] }),
    }
    await startApp([BoxliteImageController], [{ provide: ImageCatalogService, useValue: catalog }])

    const response = await get('/api/v1/images/quay.io%2Facme%2Fapp')

    expect(response.status).toBe(200)
    expect(catalog.get).toHaveBeenCalledWith({ id: 'org-123' }, 'quay.io/acme/app')
  })

  it('creates and deletes aliases with either routing prefix', async () => {
    const digest = `sha256:${'a'.repeat(64)}`
    const catalog = {
      createAlias: jest.fn().mockResolvedValue({
        name: 'quay.io/acme/app',
        aliases: ['stable'],
        curated: false,
        versions: [],
        history: [],
      }),
      deleteAlias: jest.fn().mockResolvedValue(undefined),
    }
    await startApp([BoxliteImageController], [{ provide: ImageCatalogService, useValue: catalog }])
    const address = app.getHttpServer().address() as AddressInfo
    for (const prefix of ['', '/default']) {
      const url = `http://127.0.0.1:${address.port}/api/v1${prefix}/images/quay.io%2Facme%2Fapp/aliases`
      const created = await fetch(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ alias: 'stable', digest }),
      })
      expect(created.status).toBe(201)
      expect((await created.json()).aliases).toEqual(['stable'])
      expect((await fetch(`${url}/stable`, { method: 'DELETE' })).status).toBe(204)
      for (const selector of ['tags', 'aliases']) {
        expect((await put(`/api/v1${prefix}/images/quay.io%2Facme%2Fapp/${selector}/stable`, { digest })).status).toBe(
          404,
        )
      }
    }
    expect(catalog.createAlias).toHaveBeenCalledWith(
      { id: 'org-123' },
      'quay.io/acme/app',
      'stable',
      { digest },
      undefined,
    )
    expect(catalog.deleteAlias).toHaveBeenCalledWith({ id: 'org-123' }, 'quay.io/acme/app', 'stable')
  })

  it('validates alias creation before asking the catalog', async () => {
    const catalog = { createAlias: jest.fn() }
    await startApp([BoxliteImageController], [{ provide: ImageCatalogService, useValue: catalog }])
    const address = app.getHttpServer().address() as AddressInfo
    for (const body of [
      {},
      { alias: 'stable', digest: 'latest' },
      { alias: '-bad', digest: `sha256:${'a'.repeat(64)}` },
    ]) {
      const response = await fetch(`http://127.0.0.1:${address.port}/api/v1/images/quay.io%2Facme%2Fapp/aliases`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      })
      expect(response.status).toBe(400)
    }
    expect(catalog.createAlias).not.toHaveBeenCalled()
  })

  it('answers registry logins with or without a routing prefix', async () => {
    const registries = { list: jest.fn().mockResolvedValue([]) }
    await startApp([BoxliteRegistryController], [{ provide: RegistriesService, useValue: registries }])

    for (const path of ['/api/v1/images/registries', '/api/v1/default/images/registries']) {
      const response = await get(path)
      expect(response.status).toBe(200)
      expect(await response.json()).toEqual({ registries: [] })
    }
    expect(registries.list).toHaveBeenCalledWith('org-123')
  })

  it('gives literal proxy and Box roots precedence over organization aliases', async () => {
    const proxies = {
      list: jest.fn().mockResolvedValue([]),
      get: jest.fn(async (_org: string, name: string) => ({ name, revision: 1 })),
    }
    const controllers: any[] = Reflect.getMetadata(MODULE_METADATA.CONTROLLERS, BoxliteRestModule)
    await startApp(
      controllers.filter(
        (controller) =>
          controller === BoxliteBoxController ||
          controller === BoxliteOutboundProxyController ||
          controller.prototype instanceof BoxliteOutboundProxyController,
      ),
      [
        { provide: ProxyRegistryStore, useValue: proxies },
        {
          provide: BoxService,
          useValue: {
            findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'proxies' }),
            findInventory: jest.fn().mockResolvedValue([]),
            toBoxDtoWithExitCode: jest.fn().mockResolvedValue({ id: 'proxies' }),
            toBoxDtos: jest.fn().mockResolvedValue([]),
          },
        },
      ],
    )

    for (const prefix of ['', '/default', '/570b5c53-819f-4307-845a-ecf97d838989']) {
      for (const name of ['boxes', 'proxies', 'volumes', 'checkpoints', 'domains', 'images']) {
        const response = await get(`/api/v1${prefix}/proxies/${name}`)
        expect(response.status).toBe(200)
        expect(await response.json()).toEqual({ name, revision: 1 })
        expect(proxies.get).toHaveBeenLastCalledWith('org-123', name)
      }
    }
    const box = await get('/api/v1/boxes/proxies')
    expect(box.status).toBe(200)
    expect(await box.json()).toMatchObject({ box_id: 'proxies' })
  })

  it('refuses a registry login id that is not a UUID before the service sees it', async () => {
    const registries = { delete: jest.fn() }
    await startApp([BoxliteRegistryController], [{ provide: RegistriesService, useValue: registries }])
    const address = app.getHttpServer().address() as AddressInfo

    const response = await fetch(`http://127.0.0.1:${address.port}/api/v1/images/registries/not-a-uuid`, {
      method: 'DELETE',
    })

    expect(response.status).toBe(400)
    expect(registries.delete).not.toHaveBeenCalled()
  })

  it('matches websocket attach upgrades with or without a routing prefix', () => {
    const service = new BoxliteWsProxyService(
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as never,
    )

    expect(service.matchAttachPath('/api/v1/boxes/box-1/executions/exec-1/attach')).toEqual({
      boxId: 'box-1',
      execId: 'exec-1',
    })
    expect(service.matchAttachPath('/api/v1/default/boxes/box-1/executions/exec-1/attach?ticket=t')).toEqual({
      boxId: 'box-1',
      execId: 'exec-1',
      tenant: 'default',
    })
  })

  it('does not route HTTP duplex tunnels through the websocket proxy', () => {
    const service = new BoxliteWsProxyService(
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as never,
    )

    expect(service.matchAttachPath('/api/v1/boxes/box-1/network/tunnel?port=3000')).toBeNull()
  })
})
