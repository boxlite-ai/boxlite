/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NotFoundException, type INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import type { AddressInfo } from 'net'
import { createProxyMiddleware } from 'http-proxy-middleware'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { BodyParserErrorModule } from '../common/modules/body-parser-error.module'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxService } from '../box/services/box.service'
import { subscribeBusinessEvents } from '../common/utils/business-event.util'
import { RunnerService } from '../box/services/runner.service'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { RunnerProxyAgents } from './runner-proxy-agents'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: jest.fn(),
  fixRequestBody: jest.fn(),
}))
jest.mock('uuid', () => ({ v4: jest.fn(() => 'mock-uuid'), validate: jest.fn(() => true) }))

const auth = { organizationId: 'org-1', organization: { id: 'org-1', suspended: false } } as never
const running = { state: 'started', desiredState: 'started' }

function makeHarness(box: Record<string, unknown>) {
  const proxyHandler = jest.fn()
  jest.mocked(createProxyMiddleware).mockReturnValue(proxyHandler as never)
  const boxService = {
    findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-uuid', runnerId: 'runner-1', autoResume: true, ...box }),
    updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
  }
  const runnerService = { findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'k' }) }
  const autoResume = { ensureReady: jest.fn().mockResolvedValue(undefined) }
  const controller = new BoxliteProxyController(
    boxService as never,
    runnerService as never,
    autoResume as never,
    {} as never,
    { forTarget: () => ({}), forTransfer: () => ({}) } as never,
    { assertOrganizationIsNotSuspended: () => undefined } as never,
  )
  const call = (route: 'configureSsh' | 'enableSsh' | 'getSshStatus' | 'disableSsh') =>
    controller[route](auth, 'my-box', { url: '/ssh' } as never, {} as never, jest.fn())
  return { call, boxService, autoResume, proxyHandler }
}

function proxiedPath(req: unknown): string {
  const options = jest.mocked(createProxyMiddleware).mock.calls[0][0]
  return (options.pathRewrite as (path: string, req: unknown) => string)('/ignored', req)
}

describe('BoxliteProxyController SSH routes', () => {
  beforeEach(() => jest.clearAllMocks())

  describe('configureSsh', () => {
    it('proxies a running box exactly once, counting it as activity', async () => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness(running)

      await call('configureSsh')

      expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('my-box', 'org-1')
      expect(boxService.updateLastActivityAt).toHaveBeenCalledWith('box-uuid', expect.any(Date))
      expect(autoResume.ensureReady).toHaveBeenCalledTimes(1)

      expect(proxyHandler).toHaveBeenCalledTimes(1)
      expect(proxiedPath(proxyHandler.mock.calls[0][0])).toBe('/v1/boxes/box-uuid/ssh')
    })

    it('records a start which finishes between admission and the lifecycle lock', async () => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness({ state: 'starting', desiredState: 'started' })
      const lifecycle = { ensureStartedForProxy: jest.fn().mockResolvedValue({ id: 'box-uuid', ...running }) }
      const lock = { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn().mockResolvedValue(undefined) }
      const resume = new BoxAutoResumeService(
        lifecycle as never,
        {} as never,
        { assertOrganizationIsNotSuspended: () => undefined } as never,
        lock as never,
      )
      autoResume.ensureReady.mockImplementation(resume.ensureReady.bind(resume))
      const outcomes: string[] = []
      const dispose = subscribeBusinessEvents((event) => {
        if (event['event.name'] === 'cloud.box.resume') outcomes.push(event['event.outcome'])
      })
      try {
        await call('configureSsh')
        expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
        expect(lifecycle.ensureStartedForProxy).toHaveBeenCalledTimes(1)
        expect(proxyHandler).toHaveBeenCalledTimes(1)
        expect(outcomes).toEqual(['requested', 'success'])
      } finally {
        dispose()
      }
    })

    it('resumes a stopped box that runs its image default command', async () => {
      const { call, autoResume, proxyHandler } = makeHarness({ state: 'stopped', desiredState: 'stopped' })

      await call('configureSsh')

      expect(autoResume.ensureReady).toHaveBeenCalledWith(
        expect.objectContaining({ id: 'box-uuid', state: 'stopped' }),
        expect.anything(),
        expect.any(Function),
        {
          requestedAt: expect.any(Date),
          monotonicStart: expect.any(Number),
        },
      )
      expect(proxyHandler).toHaveBeenCalledTimes(1)
    })

    describe.each(['stopped', 'unknown'])('with a stored %s state and desired started', (state) => {
      it.each(['cmd', 'entrypoint'])('waits for the submitted start with an explicit %s', async (command) => {
        const { call, boxService, autoResume, proxyHandler } = makeHarness({
          state,
          desiredState: 'started',
          pending: false,
          [command]: ['/init'],
        })
        const conditionalStartForProxy = jest.fn()
        Object.assign(boxService, {
          organizationService: { assertOrganizationIsNotSuspended: jest.fn() },
          boxRepository: { conditionalStartForProxy },
          eventEmitter: { emit: jest.fn() },
          ensureStartedForProxy: BoxService.prototype.ensureStartedForProxy.bind(boxService),
        })
        let finishStart!: () => void
        const started = new Promise<void>((resolve) => (finishStart = resolve))
        let observeWait!: () => void
        const waiting = new Promise<void>((resolve) => (observeWait = resolve))
        const waitForStarted = jest.fn(() => {
          observeWait()
          return started
        })
        const lock = { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn().mockResolvedValue(undefined) }
        const resume = new BoxAutoResumeService(
          boxService as never,
          { waitForStarted } as never,
          { assertOrganizationIsNotSuspended: () => undefined } as never,
          lock as never,
        )
        autoResume.ensureReady.mockImplementation(resume.ensureReady.bind(resume))

        const request = call('configureSsh')
        try {
          await Promise.race([waiting, request])
          await new Promise<void>((resolve) => setImmediate(resolve))
          expect(waitForStarted).toHaveBeenCalledWith(
            'box-uuid',
            'org-1',
            30,
            expect.any(Function),
            undefined,
            undefined,
            'resume',
          )
          expect(waitForStarted).toHaveBeenCalledTimes(1)
          expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(2)
          expect(proxyHandler).not.toHaveBeenCalled()
          expect(conditionalStartForProxy).not.toHaveBeenCalled()
        } finally {
          finishStart()
          await request
        }

        expect(proxyHandler).toHaveBeenCalledTimes(1)
        expect(conditionalStartForProxy).not.toHaveBeenCalled()
        expect(lock.unlock).toHaveBeenCalledTimes(1)
      })
    })

    it('admits a box that already reads as started without a second read; a stop racing the read surfaces at the runner', async () => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness(running)
      const stopped = {
        ...running,
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: true,
        cmd: ['sleep'],
        state: 'stopped',
        desiredState: 'stopped',
        pending: false,
      }
      boxService.findOneByIdOrName
        .mockResolvedValueOnce({ id: 'box-uuid', runnerId: 'runner-1', autoResume: true, cmd: ['sleep'], ...running })
        .mockResolvedValue(stopped)
      const conditionalStartForProxy = jest.fn()
      Object.assign(boxService, {
        organizationService: { assertOrganizationIsNotSuspended: jest.fn() },
        boxRepository: { conditionalStartForProxy },
        eventEmitter: { emit: jest.fn() },
        ensureStartedForProxy: BoxService.prototype.ensureStartedForProxy.bind(boxService),
      })
      const lock = { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn().mockResolvedValue(undefined) }
      const resume = new BoxAutoResumeService(
        boxService as never,
        { waitForStarted: jest.fn().mockResolvedValue(undefined) } as never,
        { assertOrganizationIsNotSuspended: () => undefined } as never,
        lock as never,
      )
      autoResume.ensureReady.mockImplementation(resume.ensureReady.bind(resume))

      await call('configureSsh')

      // The optimistic path reads once and starts nothing: no lifecycle lock,
      // no implicit start. A stop that races the read is the runner's
      // rejection to report, not a local 409 — the config write itself still
      // cannot reach a stopped box.
      expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
      expect(conditionalStartForProxy).not.toHaveBeenCalled()
      expect(lock.lock).not.toHaveBeenCalled()
      expect(lock.unlock).not.toHaveBeenCalled()
      expect(proxyHandler).toHaveBeenCalledTimes(1)
    })

    it.each([
      [
        'auto-resume is off',
        { state: 'stopped', desiredState: 'stopped', autoResume: false },
        'auto-resume is disabled',
      ],
      [
        'auto-resume is off during a submitted start',
        { state: 'stopped', desiredState: 'started', autoResume: false, cmd: ['sleep'] },
        'auto-resume is disabled',
      ],
      [
        'auto-resume is off during creation',
        { state: 'unknown', desiredState: 'started', autoResume: false, entrypoint: ['/init'] },
        'auto-resume is disabled',
      ],
      [
        'a stopped box has an explicit cmd',
        { state: 'stopped', desiredState: 'stopped', cmd: ['sleep'] },
        'explicit cmd',
      ],
      [
        'a stopped box has an explicit entrypoint',
        { state: 'stopped', desiredState: 'stopped', entrypoint: ['/init'] },
        'explicit cmd',
      ],
      [
        'a stopping box has an entrypoint',
        { state: 'stopping', desiredState: 'stopped', entrypoint: ['/init'] },
        'explicit cmd',
      ],
      [
        'a started box being stopped has a cmd',
        { state: 'started', desiredState: 'stopped', cmd: ['sleep'] },
        'explicit cmd',
      ],
      ['the box cannot resume', { state: 'error', desiredState: 'started' }, 'is not running'],
    ])('refuses with 409 when %s, after recording activity', async (_case, box, message) => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness(box)

      await expect(call('configureSsh')).rejects.toMatchObject({
        status: 409,
        message: expect.stringContaining(message),
      })
      expect(boxService.updateLastActivityAt).toHaveBeenCalled()
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
      expect(proxyHandler).not.toHaveBeenCalled()
    })

    it.each(['creating', 'starting', 'restoring'])(
      'joins a start already in flight (%s) even with an explicit cmd',
      async (state) => {
        const { call, autoResume, proxyHandler } = makeHarness({ state, desiredState: 'started', cmd: ['sleep'] })

        await call('configureSsh')

        expect(autoResume.ensureReady).toHaveBeenCalledTimes(1)
        expect(proxyHandler).toHaveBeenCalledTimes(1)
      },
    )
  })

  describe.each(['enableSsh', 'disableSsh'] as const)('%s', (route) => {
    it('proxies once without activity or auto-resume', async () => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness(running)
      await call(route)
      expect(proxyHandler).toHaveBeenCalledTimes(1)
      expect(proxiedPath(proxyHandler.mock.calls[0][0])).toBe(
        `/v1/boxes/box-uuid/ssh${route === 'enableSsh' ? '/enable' : ''}`,
      )
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
    })

    it.each([
      { state: 'stopped', desiredState: 'stopped' },
      { state: 'stopped', desiredState: 'started' },
      { state: 'started', desiredState: 'stopped' },
      { state: 'started', desiredState: 'destroyed' },
      { state: 'starting', desiredState: 'started' },
      { state: 'error', desiredState: 'started' },
    ])('refuses a non-running box: %j', async (box) => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness(box)
      await expect(call(route)).rejects.toMatchObject({ status: 409 })
      expect(proxyHandler).not.toHaveBeenCalled()
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
    })
  })

  describe.each(['getSshStatus'] as const)('%s', (route) => {
    it.each(['started', 'stopped'])('proxies a %s box without activity or resume', async (state) => {
      const { call, boxService, autoResume, proxyHandler } = makeHarness({ state, desiredState: state })

      await call(route)

      expect(proxyHandler).toHaveBeenCalledTimes(1)
      expect(proxiedPath(proxyHandler.mock.calls[0][0])).toBe('/v1/boxes/box-uuid/ssh')
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
    })

    it.each(['starting', 'stopping', 'creating', 'error', 'archived'])('refuses a %s box with 409', async (state) => {
      const { call, autoResume, proxyHandler } = makeHarness({ state, desiredState: 'started' })

      await expect(call(route)).rejects.toMatchObject({ status: 409, message: expect.stringContaining(state) })
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
      expect(proxyHandler).not.toHaveBeenCalled()
    })
  })

  it.each(['configureSsh', 'enableSsh', 'getSshStatus', 'disableSsh'] as const)(
    '%s answers 404 for a box outside the organization',
    async (route) => {
      const { call, boxService, proxyHandler } = makeHarness(running)
      boxService.findOneByIdOrName.mockRejectedValue(new NotFoundException('Box my-box not found'))

      await expect(call(route)).rejects.toMatchObject({ status: 404 })
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(proxyHandler).not.toHaveBeenCalled()
    },
  )
})

type SshApp = {
  app: INestApplication
  findOneByIdOrName: jest.Mock
  updateLastActivityAt: jest.Mock
  proxyHandler: jest.Mock
}

// A Nest app around the proxy controller. With `principal` the real
// OrganizationResourceActionGuard checks that caller's key; without it every
// caller is admitted.
async function startSshApp(principal?: Record<string, unknown>): Promise<SshApp> {
  jest.clearAllMocks()
  const findOneByIdOrName = jest
    .fn()
    .mockResolvedValue({ id: 'box-uuid', runnerId: 'runner-1', autoResume: true, ...running })
  const updateLastActivityAt = jest.fn().mockResolvedValue(undefined)
  // Stand in for the runner: answer with what the proxy would have sent.
  const proxyHandler = jest.fn()
  jest.mocked(createProxyMiddleware).mockImplementation((options) => {
    proxyHandler.mockImplementation((req: any, res: any) =>
      res.status(200).json({
        method: req.method,
        path: (options.pathRewrite as (path: string, req: unknown) => string)(req.url, req),
        body: req.body,
      }),
    )
    return proxyHandler as never
  })
  let builder = Test.createTestingModule({
    imports: [BodyParserErrorModule],
    controllers: [BoxliteProxyController],
    providers: [
      { provide: BoxService, useValue: { findOneByIdOrName, updateLastActivityAt } },
      { provide: RunnerService, useValue: { findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local' }) } },
      { provide: BoxAutoResumeService, useValue: { ensureReady: jest.fn().mockResolvedValue(undefined) } },
      { provide: RunnerProxyAgents, useValue: { forTarget: () => ({}), forTransfer: () => ({}) } },
      { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
      {
        provide: OrganizationUserService,
        useValue: {
          findOneCached: async (organizationId: string, userId: string) => ({ organizationId, userId, role: 'member' }),
        },
      },
      { provide: getRedisConnectionToken(), useValue: { get: async () => null, set: async () => 'OK' } },
    ],
  })
    .useMocker(() => ({}))
    .overrideGuard(CombinedAuthGuard)
    .useValue({
      canActivate: (context: any) => {
        context.switchToHttp().getRequest().user = principal ?? {
          organizationId: 'org-1',
          organization: { id: 'org-1' },
        }
        return true
      },
    })
    .overrideGuard(AuthenticatedRateLimitGuard)
    .useValue({ canActivate: () => true })
  if (!principal) {
    builder = builder.overrideGuard(OrganizationResourceActionGuard).useValue({ canActivate: () => true })
  }
  const app = (await builder.compile()).createNestApplication()
  app.setGlobalPrefix('api')
  await app.listen(0, '127.0.0.1')
  return { app, findOneByIdOrName, updateLastActivityAt, proxyHandler }
}

function send(app: INestApplication, method: string, path: string, body?: string): Promise<Response> {
  const address = app.getHttpServer().address() as AddressInfo
  return fetch(`http://127.0.0.1:${address.port}${path}`, {
    method,
    headers: body === undefined ? undefined : { 'content-type': 'application/json' },
    body,
  })
}

const sshConfig = { listen_address: '0.0.0.0:2222', host_private_key: 'k', accounts: [{ login: 'alice' }] }

describe('SSH REST routing', () => {
  let ssh: SshApp

  beforeEach(async () => {
    ssh = await startSshApp()
  })

  afterEach(async () => {
    await ssh?.app.close()
  })

  it.each(['/api/v1/boxes/my-box/ssh', '/api/v1/default/boxes/my-box/ssh'])(
    'routes every SSH method on %s to the runner by internal id',
    async (path) => {
      for (const [method, body] of [
        ['POST', sshConfig],
        ['GET', undefined],
        ['DELETE', undefined],
      ] as const) {
        const response = await send(ssh.app, method, path, body && JSON.stringify(body))

        expect(response.status).toBe(200)
        expect(await response.json()).toMatchObject({ method, path: '/v1/boxes/box-uuid/ssh', ...(body && { body }) })
      }
      const enabled = await send(ssh.app, 'POST', `${path}/enable`)
      expect(enabled.status).toBe(200)
      expect(await enabled.json()).toMatchObject({ method: 'POST', path: '/v1/boxes/box-uuid/ssh/enable' })
      expect(ssh.findOneByIdOrName).toHaveBeenCalledWith('my-box', 'org-1')
    },
  )

  it('rejects malformed JSON without echoing it', async () => {
    const response = await send(
      ssh.app,
      'POST',
      '/api/v1/boxes/my-box/ssh',
      '{"host_private_key":"PRIVATE-KEY-MATERIAL',
    )

    expect(response.status).toBe(400)
    expect(await response.text()).not.toContain('PRIVATE-KEY-MATERIAL')
    expect(ssh.findOneByIdOrName).not.toHaveBeenCalled()
  })
})

describe('SSH REST permissions', () => {
  let ssh: SshApp

  beforeEach(async () => {
    // A member's API key that holds no box permission.
    ssh = await startSshApp({
      userId: 'member',
      role: 'user',
      organizationId: 'org-1',
      apiKey: { organizationId: 'org-1', permissions: [] },
    })
  })

  afterEach(async () => {
    await ssh?.app.close()
  })

  it.each([
    ['POST', JSON.stringify(sshConfig), ''],
    ['DELETE', undefined, ''],
    ['POST', undefined, '/enable'],
  ])('refuses %s without write:boxes before any activity or proxying', async (method, body, suffix) => {
    const response = await send(ssh.app, method, `/api/v1/boxes/my-box/ssh${suffix}`, body)

    expect(response.status).toBe(403)
    expect(ssh.findOneByIdOrName).not.toHaveBeenCalled()
    expect(ssh.updateLastActivityAt).not.toHaveBeenCalled()
    expect(ssh.proxyHandler).not.toHaveBeenCalled()
  })

  it('lets any member read SSH status', async () => {
    const response = await send(ssh.app, 'GET', '/api/v1/boxes/my-box/ssh')

    expect(response.status).toBe(200)
    expect(await response.json()).toMatchObject({ method: 'GET', path: '/v1/boxes/box-uuid/ssh' })
  })
})
