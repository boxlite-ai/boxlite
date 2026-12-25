// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { type ExecutionContext, type INestApplication, type Type, RequestMethod } from '@nestjs/common'
import { METHOD_METADATA, MODULE_METADATA, PATH_METADATA } from '@nestjs/common/constants'
import { Test } from '@nestjs/testing'
import type { AddressInfo } from 'node:net'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxModule } from '../box/box.module'
import { PreviewController } from '../box/controllers/preview.controller'
import { Box } from '../box/entities/box.entity'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxState } from '../box/enums/box-state.enum'
import { AttachTicketService } from '../box/services/attach-ticket.service'
import { BoxService } from '../box/services/box.service'
import { DomainService } from '../box/services/domain.service'
import { RunnerService } from '../box/services/runner.service'
import { TunnelService } from '../box/services/tunnel.service'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { UserService } from '../user/user.service'
import { BoxliteDomainController } from './boxlite-domain.controller'
import { BoxliteRestModule } from './boxlite-rest.module'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: () => (_req: unknown, res: { end: (body: string) => void }) => res.end('reached the Runner'),
  fixRequestBody: jest.fn(),
}))

/** What a teammate can do with a private Box: see it and delete it. */
const OPEN_TO_TEAMMATES = [
  'BoxController.getBox',
  'BoxliteBoxController.getBox',
  'BoxliteBoxController.getBoxUsage',
  'BoxliteBoxController.headBox',
  'BoxliteBoxController.removeBox',
]

/** A valid request must reach the check, so it cannot pass on bad input. */
const UPLOAD = { 'content-type': 'application/octet-stream', 'upload-offset': '0' }

type Route = { name: string; controller: Type; method: string; path: string }

/** Every route of both modules that names a Box, found the way Nest finds them, so a new one cannot be forgotten. */
const routes: Route[] = [BoxModule, BoxliteRestModule]
  .flatMap((module): Type[] => Reflect.getMetadata(MODULE_METADATA.CONTROLLERS, module))
  .flatMap((controller) =>
    Object.getOwnPropertyNames(controller.prototype).flatMap((handler) => {
      const metadata = (key: string) => Reflect.getMetadata(key, controller.prototype[handler] ?? {})
      if (handler === 'constructor' || metadata(METHOD_METADATA) === undefined) return []
      const base = [Reflect.getMetadata(PATH_METADATA, controller)].flat().at(-1)
      const path = `/${base}/${[metadata(PATH_METADATA)].flat()[0]}`.replace(/\/+/g, '/')
      const method = metadata(METHOD_METADATA) === RequestMethod.ALL ? 'POST' : RequestMethod[metadata(METHOD_METADATA)]
      return /:boxId/.test(path) ? [{ name: `${controller.name}.${handler}`, controller, method, path }] : []
    }),
  )

/** Stands in for every service the routes do not need: each method resolves to nothing. */
const anything = (known: Record<string, unknown> = {}): object =>
  new Proxy(known, {
    get: (_, key) => (key === 'then' ? undefined : (known[String(key)] ?? jest.fn().mockResolvedValue(undefined))),
  })

describe('a private Box', () => {
  let app: INestApplication
  let base: string
  let user: Record<string, unknown>
  const previousConsole = process.env.AGENTS_CONSOLE_ENABLED
  const box = Object.assign(new Box('us', 'secret-box'), {
    organizationId: 'org',
    runnerId: 'runner',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    inboundEnabled: true,
    pending: false,
  })
  const missing = `Box with ID or name ${box.id} not found`
  const recover = jest.fn(async () => box)
  const find = jest.fn(async (): Promise<Box> => box)
  const issue = jest.fn(async () => 'a ticket')
  const boxes = anything({
    recover,
    findOneByIdOrName: find,
    findStartedExecAdmissionById: jest.fn(async () => box),
    findOne: jest.fn(async () => box),
    getOrganizationId: jest.fn(async () => 'org'),
  })

  beforeAll(async () => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    const signedIn = {
      canActivate(context: ExecutionContext) {
        context.switchToHttp().getRequest().user = user
        return true
      },
    }
    const open = { canActivate: () => true }
    const module = await Test.createTestingModule({
      controllers: [...new Set([...routes.map(({ controller }) => controller), BoxliteDomainController])],
      providers: [{ provide: BoxService, useValue: boxes }],
    })
      .useMocker((token) => {
        if (token === UserService) return { findOne: async (id: string) => ({ id, role: 'user' }) }
        if (token === OrganizationUserService) return { exists: async () => true }
        if (token === TunnelService) return anything({ access: async () => 'a grant' })
        if (token === AttachTicketService) return { issue }
        if (token === DomainService) return anything({ owned: async () => ({}) })
        if (token === RunnerService)
          return anything({ findOne: async () => ({ apiUrl: 'http://runner', apiKey: 'k' }) })
        if (token === TypedConfigService)
          return { get: (key: string) => key === 'fileUploadChunksEnabled' || undefined }
        return anything()
      })
      .overrideGuard(CombinedAuthGuard)
      .useValue(signedIn)
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue(open)
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue(open)
      .compile()
    app = module.createNestApplication({ logger: false })
    await app.listen(0, '127.0.0.1')
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}`
  })
  afterAll(async () => {
    if (previousConsole === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
    else process.env.AGENTS_CONSOLE_ENABLED = previousConsole
    await app?.close()
  })
  beforeEach(() => {
    box.ownerId = 'ana'
  })

  const as = (userId: string, more = {}) => ({
    userId,
    organizationId: 'org',
    organization: { id: 'org' },
    role: 'user',
    ...more,
  })
  async function call(who: Record<string, unknown>, method: string, path: string, body?: unknown) {
    user = who
    const response = await fetch(base + path, {
      method,
      headers: method === 'PATCH' ? { ...UPLOAD } : { 'content-type': 'application/json' },
      body:
        method === 'GET' || method === 'HEAD'
          ? undefined
          : JSON.stringify(body ?? (method === 'PUT' ? { mode: 'enabled' } : {})),
      signal: AbortSignal.timeout(5000),
    })
    return { status: response.status, text: await response.text() }
  }
  const fill = ({ path }: Route) =>
    path
      .replace(/:boxId(OrName)?/, box.id)
      .replace(':prefix', 'org')
      .replace(':port', '3000')
      .replace(':uploadId', '00000000-0000-0000-0000-000000000000')
      .replace(/\*\w+/, 'x')
      .replace(/:\w+/g, 'x') + '?port=3000'

  const closed = routes.filter(({ name }) => !OPEN_TO_TEAMMATES.includes(name))

  it('has a route list to check', () => {
    expect(closed.length).toBeGreaterThan(30)
    expect(routes.map(({ name }) => name)).toEqual(expect.arrayContaining(OPEN_TO_TEAMMATES))
  })

  it.each(closed.map((route) => [route.name, route] as const))('is hidden from a teammate by %s', async (_, route) => {
    const { status, text } = await call(as('ben'), route.method, fill(route))
    // Routes only a Runner or the proxy may call refuse every person.
    if (status === 403) expect(text).not.toContain('reached the Runner')
    else expect({ status, text }).toEqual({ status: 404, text: expect.stringContaining(missing) })
  })

  it.each(closed.map((route) => [route.name, route] as const))(
    'is not hidden from its owner by %s',
    async (_, route) => {
      expect((await call(as('ana'), route.method, fill(route))).text).not.toContain(missing)
    },
  )

  const open = routes.filter(({ name }) => OPEN_TO_TEAMMATES.includes(name))
  it.each(open.map((route) => [route.name, route] as const))(
    'can be reached by a teammate through %s',
    async (_, route) => {
      expect((await call(as('ben'), route.method, fill(route))).text).not.toContain(missing)
    },
  )

  it.each(routes.filter(({ method }) => method === 'GET').map((route) => [route.name, route] as const))(
    'is as hidden from a teammate by HEAD as by GET through %s',
    async (_, route) => {
      const hidden = async (method: string) => (await call(as('ben'), method, fill(route))).status === 404
      expect(await hidden('HEAD')).toBe(await hidden('GET'))
    },
  )

  it('recovers the Box that was checked, even when another Box has taken its name since', async () => {
    box.ownerId = null
    recover.mockClear()
    await call(as('ben'), 'POST', `/box/${box.name}/recover`)
    expect(recover).toHaveBeenCalledTimes(1)
    expect(recover).toHaveBeenCalledWith(box.id, { id: 'org' }, expect.anything())
  })

  it('issues an attach ticket for the Box that was checked, even when another Box has taken its name since', async () => {
    box.ownerId = null
    const renamed = Object.assign(new Box('us', box.name), { organizationId: 'org', ownerId: 'ana' })
    find.mockResolvedValueOnce(box).mockResolvedValueOnce(renamed)
    const { status } = await call(as('ben'), 'POST', `/box/${box.name}/attach-tickets`, { executionId: 'e1' })
    find.mockReset().mockImplementation(async () => box)
    expect(status).toBe(200)
    expect(issue).toHaveBeenCalledWith(expect.objectContaining({ boxId: box.id, userId: 'ben' }))
  })

  it('stays hidden from a platform administrator who is signed in as a member', async () => {
    const { status } = await call(as('ben', { role: 'admin' }), 'POST', `/v1/org/boxes/${box.id}/stop`)
    expect(status).toBe(404)
  })

  it('leaves a Box without an owner open to the whole organization', async () => {
    box.ownerId = null
    expect(await call(as('ben'), 'POST', `/v1/org/boxes/${box.id}/exec`)).toMatchObject({ text: 'reached the Runner' })
  })

  it('refuses a teammate whom the preview proxy asks about', async () => {
    const path = `/preview/${box.id}/tunnels/3000/access`
    expect(routes.map(({ controller }) => controller)).toContain(PreviewController)
    expect((await call({ role: 'proxy' }, 'POST', path, { userId: 'ben' })).status).toBe(404)
    expect(await call({ role: 'proxy' }, 'POST', path, { userId: 'ana' })).toEqual({ status: 200, text: 'a grant' })
  })

  it('takes a domain only from its owner', async () => {
    const target = { type: 'box', box: box.id, port: 3000 }
    const bind = (who: string) =>
      call(as(who, { role: 'admin' }), 'PUT', '/v1/org/domains/app.example.com/target', target)
    expect(await bind('ben')).toEqual({ status: 404, text: expect.stringContaining(missing) })
    expect((await bind('ana')).text).not.toContain(missing)
  })
})
