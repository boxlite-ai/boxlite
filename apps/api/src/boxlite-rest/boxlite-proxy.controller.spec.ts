/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { boxApiFailure } from '../../test/http-failure'
import { billingAdmission } from '../box/services/billing-admission'
import { EventEmitter } from 'node:events'
import { ForbiddenException, HttpStatus, Logger, NotFoundException, RequestMethod } from '@nestjs/common'
import { HTTP_CODE_METADATA, METHOD_METADATA, PATH_METADATA, ROUTE_ARGS_METADATA } from '@nestjs/common/constants'
import { Reflector } from '@nestjs/core'
import { createProxyMiddleware, fixRequestBody, type Options } from 'http-proxy-middleware'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { AUDIT_CONTEXT_KEY } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { hasNoEffect } from '../common/replay-no-effect'
import { Context } from '../common/context/context'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { SystemRole } from '../user/enums/system-role.enum'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: jest.fn(),
  fixRequestBody: jest.fn(),
}))
jest.mock('uuid', () => ({ v4: jest.fn(() => 'mock-uuid'), validate: jest.fn(() => true) }))

const activeAuth = {
  organizationId: 'org-1',
  organization: { id: 'org-1', suspended: false } as any,
}

function postExec(controller: BoxliteProxyController, box = 'public-box') {
  const req = { url: '/exec', method: 'POST' }
  return controller.proxyExec(activeAuth as never, box, req as never, new EventEmitter() as never, jest.fn())
}

function makeHarness() {
  const proxyHandler = jest.fn()
  jest.mocked(createProxyMiddleware).mockReturnValue(proxyHandler as never)
  const boxService = {
    findStartedExecAdmissionById: jest.fn().mockResolvedValue(null),
    findOneByIdOrName: jest.fn().mockResolvedValue({
      id: 'box-uuid',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      autoResume: true,
      state: 'started',
      inboundEnabled: true,
    }),
    updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
    networkTunnelUrlFor: jest.fn().mockResolvedValue('https://3000-box.proxy.test'),
  }
  const runnerService = {
    findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }),
  }
  const autoResume = { ensureReady: jest.fn().mockResolvedValue(undefined) }
  const organizationService = { assertOrganizationIsNotSuspended: jest.fn() }
  const tunnelService = {
    prepare: jest.fn().mockResolvedValue({ isPublic: true, token: null }),
    revoke: jest.fn().mockResolvedValue(undefined),
  }
  const proxyAgents = { forTarget: jest.fn(() => ({})), forTransfer: jest.fn(() => ({})) }
  const controller = new BoxliteProxyController(
    boxService as never,
    runnerService as never,
    autoResume as never,
    tunnelService as never,
    proxyAgents as never,
    organizationService as never,
  )
  return {
    controller,
    boxService,
    runnerService,
    autoResume,
    organizationService,
    tunnelService,
    proxyHandler,
    proxyAgents,
  }
}

describe('BoxliteProxyController', () => {
  afterEach(() => billingAdmission.replace([]))

  it.each(['started', 'stopped'])('declines guest work on a %s Box before activity or dispatch', async (state) => {
    const { controller, boxService, autoResume, proxyHandler } = makeHarness()
    billingAdmission.replace(['org-1'])
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box',
      organizationId: 'org-1',
      runnerId: 'runner',
      state,
      autoResume: true,
    })
    const response = new EventEmitter()
    await expect(
      controller.proxyExec(activeAuth as never, 'box', { method: 'POST' } as never, response as never, jest.fn()),
    ).rejects.toMatchObject({
      response: {
        code: 'insufficient_balance',
        message: 'Insufficient balance. Top up your organization to continue.',
      },
    })
    expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it('refuses a file request whose readiness may have started the Box as not retryable', async () => {
    const { controller, autoResume, proxyHandler } = makeHarness()
    autoResume.ensureReady.mockImplementationOnce(async () => billingAdmission.replace(['org-1']))

    const request = { method: 'GET', url: '/files' }
    const error = await controller
      .proxyFiles(activeAuth as never, 'box', request as never, {} as never, jest.fn())
      .catch((error: unknown) => error)
    expect(error).toMatchObject({ response: { code: 'insufficient_balance' } })
    expect(hasNoEffect(error)).toBe(false)
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it.each(['started', 'stopped'])('signals a %s execution only if it can proceed without a wake', async (state) => {
    const { controller, boxService, autoResume, proxyHandler } = makeHarness()
    billingAdmission.replace(['org-1'])
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box',
      runnerId: 'runner',
      organizationId: 'org-1',
      state,
      desiredState: state,
      autoResume: true,
    })
    const signal = controller.proxyExecSignal(
      activeAuth as never,
      'box',
      'exec',
      { method: 'POST' } as never,
      new EventEmitter() as never,
      jest.fn(),
    )
    if (state === 'started') {
      await signal
      expect(proxyHandler).toHaveBeenCalledTimes(1)
    } else {
      await expect(signal).rejects.toMatchObject({ response: { code: 'insufficient_balance' } })
      expect(proxyHandler).not.toHaveBeenCalled()
    }
    expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
  })

  it('refuses stopped exec when auto-resume is disabled', async () => {
    const { controller, boxService, autoResume, proxyHandler } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'stopped',
      desiredState: 'stopped',
    } as never)

    expect(await boxApiFailure(postExec(controller, 'mybox'))).toMatchObject({
      status: 409,
      response: { code: 'invalid_state', message: expect.stringContaining('auto-resume is disabled') },
    })
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it.each(['pending', 'rejected'])(
    'refuses %s commercial admission before proxy side effects',
    async (creationAdmission) => {
      const { controller, boxService, autoResume, proxyHandler, tunnelService } = makeHarness()
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: true,
        state: 'started',
        inboundEnabled: true,
        creationAdmission,
      } as never)

      const refusal = await controller
        .proxyExec(activeAuth as never, 'box-uuid', { method: 'POST' } as never, new EventEmitter() as never, jest.fn())
        .catch((error: Error) => error)
      expect(refusal).toMatchObject({ status: 409 })
      // Keyed exec retries after admission; a pre-dispatch refusal is no effect.
      expect(hasNoEffect(refusal)).toBe(true)
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
      expect(proxyHandler).not.toHaveBeenCalled()
      await expect(
        controller.proxyNetworkTunnel(activeAuth as never, 'box-uuid', 3000, Context.user(), {}),
      ).rejects.toMatchObject({ status: 409 })
      expect(tunnelService.prepare).not.toHaveBeenCalled()
    },
  )

  it('passes the private choice and returns only the URI and access descriptor', async () => {
    const { controller, tunnelService } = makeHarness()
    tunnelService.prepare.mockResolvedValue({ isPublic: false, token: 'blt_first-secret' })
    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'mybox', 3000, Context.user(), { isPublic: false }),
    ).resolves.toEqual({ uri: 'https://3000-box.proxy.test', isPublic: false, token: 'blt_first-secret' })
    expect(tunnelService.prepare).toHaveBeenCalledWith('box-uuid', 3000, false)
  })
  beforeEach(() => jest.clearAllMocks())
  afterEach(() => jest.useRealTimers())

  it('requires box write permission to declare a public port', () => {
    const reflector = new Reflector()
    expect(
      reflector.get(RequiredOrganizationResourcePermissions, BoxliteProxyController.prototype.proxyNetworkTunnel),
    ).toEqual([OrganizationResourcePermission.WRITE_BOXES])
  })

  it('revokes a public port with DELETE, answering 204, under box write permission', () => {
    const reflector = new Reflector()
    const handler = BoxliteProxyController.prototype.revokeNetworkTunnel

    expect(Reflect.getMetadata(METHOD_METADATA, handler)).toBe(RequestMethod.DELETE)
    expect(Reflect.getMetadata(PATH_METADATA, handler)).toBe(':boxId/network/tunnel')
    expect(Reflect.getMetadata(HTTP_CODE_METADATA, handler)).toBe(HttpStatus.NO_CONTENT)
    expect(reflector.get(RequiredOrganizationResourcePermissions, handler)).toEqual([
      OrganizationResourcePermission.WRITE_BOXES,
    ])
  })

  it('revokes the port of the box the caller names, whatever its inbound mode or state', async () => {
    const { controller, boxService, tunnelService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'stopped',
      inboundEnabled: false,
    })

    await controller.revokeNetworkTunnel(activeAuth as never, 'public-box', 3000)

    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('public-box', 'org-1')
    expect(tunnelService.revoke).toHaveBeenCalledWith('box-uuid', 3000, 'all')
  })

  it('does not revoke anything for a box outside the organization', async () => {
    const { controller, boxService, tunnelService } = makeHarness()
    boxService.findOneByIdOrName.mockRejectedValue(new NotFoundException('Box public-box not found'))

    await expect(controller.revokeNetworkTunnel(activeAuth as never, 'public-box', 3000)).rejects.toMatchObject({
      status: 404,
    })
    expect(tunnelService.revoke).not.toHaveBeenCalled()
  })

  it('rewrites public box ids to internal box ids before proxying exec', async () => {
    const { controller, boxService, proxyHandler } = makeHarness()
    const req = { url: '/api/v1/boxes/public-box/exec', method: 'POST' }
    const res = new EventEmitter()
    const next = jest.fn()

    await controller.proxyExec(activeAuth as never, 'public-box', req as never, res as never, next)

    const proxyOptions = jest.mocked(createProxyMiddleware).mock.calls[0][0]
    const pathRewrite = proxyOptions.pathRewrite as (path: string, req: unknown) => string
    expect(pathRewrite('/api/v1/boxes/public-box/exec', req)).toBe('/v1/boxes/box-uuid/exec')
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('public-box', 'org-1')
    expect(proxyHandler).toHaveBeenCalledWith(req, res, next)
  })

  it('uses a started exec snapshot without the full Box lookup', async () => {
    const proxyHandler = jest.fn()
    jest.mocked(createProxyMiddleware).mockReturnValue(proxyHandler as never)
    const { controller, boxService, autoResume, organizationService } = makeHarness()
    boxService.findStartedExecAdmissionById.mockResolvedValue({
      id: 'snapshot-box',
      organizationId: 'org-1',
      name: 'my-box',
      runnerId: 'runner-1',
      state: 'started',
      desiredState: 'started',
      pending: false,
      autoResume: true,
      autoStop: 0,
      updatedAt: Date.now(),
    })
    const req = { url: '/api/v1/boxes/snapshot-box/exec', method: 'POST', params: {} }
    const res = new EventEmitter()

    await controller.proxyExec(activeAuth as never, 'snapshot-box', req as never, res as never, jest.fn())

    expect(boxService.findStartedExecAdmissionById).toHaveBeenCalledWith('snapshot-box', 'org-1')
    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()
    // A validated snapshot has nothing to start or wait for: skip the state
    // change lock and the fresh re-read, keep only the suspended gate.
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(organizationService.assertOrganizationIsNotSuspended).toHaveBeenCalledWith(activeAuth.organization)
    const proxyOptions = jest.mocked(createProxyMiddleware).mock.calls[0][0]
    const pathRewrite = proxyOptions.pathRewrite as (path: string, req: unknown) => string
    expect(pathRewrite('/ignored', req)).toBe('/v1/boxes/snapshot-box/exec')
  })

  it('still gates a snapshot-hit exec on a suspended organization', async () => {
    const { controller, boxService, organizationService, proxyHandler } = makeHarness()
    organizationService.assertOrganizationIsNotSuspended.mockImplementation(() => {
      throw new ForbiddenException('Organization is suspended')
    })
    boxService.findStartedExecAdmissionById.mockResolvedValue({
      id: 'snapshot-box',
      organizationId: 'org-1',
      name: 'my-box',
      runnerId: 'runner-1',
      state: 'started',
      desiredState: 'started',
      pending: false,
      autoResume: true,
      autoStop: 0,
      updatedAt: Date.now(),
    })

    await expect(postExec(controller, 'snapshot-box')).rejects.toMatchObject({ status: HttpStatus.FORBIDDEN })

    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it('keeps the auto-resume path for a snapshot miss even on an autoResume box', async () => {
    const { controller, boxService, autoResume } = makeHarness()
    boxService.findStartedExecAdmissionById.mockResolvedValue(null)

    await postExec(controller)

    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('public-box', 'org-1')
    expect(autoResume.ensureReady).toHaveBeenCalled()
  })

  it('marks an admission refusal before auto-resume and dispatch as no-effect', async () => {
    const { controller, boxService, autoResume, proxyHandler } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'stopped',
      desiredState: 'stopped',
    })
    const error = await controller
      .proxyExec(activeAuth as never, 'public-box', { method: 'POST' } as never, new EventEmitter() as never, jest.fn())
      .catch((error: unknown) => error)
    expect(error).toMatchObject({ status: 409 })
    expect(hasNoEffect(error)).toBe(true)
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(proxyHandler).not.toHaveBeenCalled()
  })
  it('lists a stopped box without resuming it or extending its idle lifetime', async () => {
    const { controller, boxService, autoResume } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      state: 'stopped',
      autoStop: 10,
    })

    const req = { url: '/api/v1/boxes/public-box/executions' }
    await controller.proxyExecList(activeAuth as never, 'public-box', req as never, {} as never, jest.fn())

    expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    const proxyOptions = jest.mocked(createProxyMiddleware).mock.calls[0][0]
    const pathRewrite = proxyOptions.pathRewrite as (path: string, req: unknown) => string
    expect(pathRewrite(req.url, req)).toBe('/v1/boxes/box-uuid/executions')
  })

  it('does not expose execution inventory outside the caller organization', async () => {
    const { controller, boxService, proxyHandler } = makeHarness()
    boxService.findOneByIdOrName.mockRejectedValue(new NotFoundException('Box public-box not found'))

    await expect(
      controller.proxyExecList(activeAuth as never, 'public-box', {} as never, {} as never, jest.fn()),
    ).rejects.toMatchObject({ status: 404 })

    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('public-box', 'org-1')
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it('routes file transfers through their own pool and keeps exec on the management pool', async () => {
    const { controller, proxyAgents } = makeHarness()
    await controller.proxyFiles(activeAuth as never, 'public-box', { url: '/files' } as never, {} as never, jest.fn())
    await postExec(controller)

    expect(proxyAgents.forTransfer).toHaveBeenCalledTimes(1)
    expect(proxyAgents.forTarget).toHaveBeenCalledTimes(1)
  })

  it.each([false, true])('isolates file and exec timeouts (file routed first: %s)', async (fileFirst) => {
    const { controller } = makeHarness()
    const file = { url: '/files' }
    const exec = { url: '/exec', method: 'POST' }
    await Promise.all([
      controller.proxyFiles(activeAuth as never, 'public-box', file as never, {} as never, jest.fn()),
      controller.proxyExec(activeAuth as never, 'public-box', exec as never, new EventEmitter() as never, jest.fn()),
    ])

    const { router } = jest.mocked(createProxyMiddleware).mock.calls[0][0]
    if (typeof router !== 'function') throw new Error('Expected a per-request runner router')
    const fileOptions: Options = {}
    const execOptions: Options = {}
    const calls = [
      [file, fileOptions],
      [exec, execOptions],
    ] as const
    for (const [request, options] of fileFirst ? calls : [...calls].reverse()) {
      await router(request as never, undefined, options)
    }
    expect(fileOptions.proxyTimeout).toBe(0)
    expect(execOptions.proxyTimeout).toBe(360000)
  })

  it('returns the public endpoint for JSON tunnel requests', async () => {
    const { controller, boxService, tunnelService } = makeHarness()

    const result = await controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user())

    expect(boxService.networkTunnelUrlFor).toHaveBeenCalledWith(expect.objectContaining({ id: 'box-uuid' }), 3000)
    expect(tunnelService.prepare).toHaveBeenCalledWith('box-uuid', 3000, true)
    expect(boxService.networkTunnelUrlFor.mock.invocationCallOrder[0]).toBeLessThan(
      tunnelService.prepare.mock.invocationCallOrder[0],
    )
    expect(result).toEqual({ uri: 'https://3000-box.proxy.test', isPublic: true, token: null })
  })

  it('does not return a tunnel URI when the declaration cannot be saved', async () => {
    const { controller, boxService, tunnelService } = makeHarness()
    tunnelService.prepare.mockRejectedValue(new Error('database unavailable'))

    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
    ).rejects.toThrow('database unavailable')
    expect(boxService.networkTunnelUrlFor).toHaveBeenCalledWith(expect.objectContaining({ id: 'box-uuid' }), 3000)
  })

  it('does not declare a public port when tunnel URL resolution fails', async () => {
    const { controller, boxService, tunnelService } = makeHarness()
    boxService.networkTunnelUrlFor.mockRejectedValue(new Error('region unavailable'))

    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
    ).rejects.toThrow('region unavailable')
    expect(tunnelService.prepare).not.toHaveBeenCalled()
  })

  it('rejects a tunnel request for a box with inbound access disabled with 409', async () => {
    const { controller, boxService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      state: 'started',
      inboundEnabled: false,
    })

    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
    ).rejects.toMatchObject({
      status: 409,
    })
    expect(boxService.networkTunnelUrlFor).not.toHaveBeenCalled()
  })

  it('rejects a tunnel request for a stopped, non-autoResume box with 409', async () => {
    const { controller, boxService, autoResume } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'stopped',
      inboundEnabled: true,
    })

    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
    ).rejects.toMatchObject({
      status: 409,
      // Pin the reason: without inboundEnabled: true this 409s at the visibility
      // gate instead, and the state policy under test never runs.
      message: expect.stringContaining('is not running'),
    })
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(boxService.networkTunnelUrlFor).not.toHaveBeenCalled()
  })

  it('hands a stopped autoResume box its tunnel URI without waking it', async () => {
    // The CONNECT on that URI wakes the box through the proxy; waking it here
    // too would only hold the caller for a start the proxy already covers.
    const { controller, boxService, autoResume, tunnelService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      state: 'stopped',
      inboundEnabled: true,
    })

    const result = await controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user())

    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(tunnelService.prepare).toHaveBeenCalledWith('box-uuid', 3000, true)
    expect(result).toEqual({ uri: 'https://3000-box.proxy.test', isPublic: true, token: null })
  })

  it('counts a tunnel request as activity so AutoStop does not reap the box', async () => {
    // POL-326: without this the box we just handed out stays
    // eligible for the idle sweeper, so the caller's tunnel dies under it.
    const { controller, boxService } = makeHarness()

    await controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user())

    expect(boxService.updateLastActivityAt).toHaveBeenCalledWith('box-uuid', expect.any(Date))
  })

  it('does not record activity for a box it refuses to expose', async () => {
    const { controller, boxService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      state: 'started',
      inboundEnabled: false,
    })

    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
    ).rejects.toMatchObject({ status: 409 })
    expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
  })

  it.each(['error', 'archived', 'archiving', 'destroying', 'resizing', 'unknown'])(
    'rejects state %s with 409, even with autoResume',
    async (state) => {
      // The proxy's wake cannot bring these to STARTED, so their URI could
      // only ever fail.
      const { controller, boxService, autoResume } = makeHarness()
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: true,
        state,
        inboundEnabled: true,
      })

      await expect(
        controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
      ).rejects.toMatchObject({ status: 409 })
      expect(autoResume.ensureReady).not.toHaveBeenCalled()
      expect(boxService.networkTunnelUrlFor).not.toHaveBeenCalled()
    },
  )

  it.each(['stopping', 'starting', 'creating', 'restoring'])(
    'hands out the URI without waking an autoResume box in state %s',
    async (state) => {
      const { controller, boxService, autoResume } = makeHarness()
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: true,
        state,
        inboundEnabled: true,
      })

      await controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user())

      expect(autoResume.ensureReady).not.toHaveBeenCalled()
      expect(boxService.networkTunnelUrlFor).toHaveBeenCalled()
    },
  )

  it.each(['creating', 'starting', 'error', 'archived', 'unknown'])(
    'rejects a tunnel request for a non-started box in state %s',
    async (state) => {
      const { controller, boxService } = makeHarness()
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: false,
        state,
        inboundEnabled: true,
      })

      await expect(
        controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
      ).rejects.toMatchObject({
        status: 409,
        message: expect.stringContaining('is not running'),
      })
      expect(boxService.networkTunnelUrlFor).not.toHaveBeenCalled()
    },
  )

  it('auto-resumes exec and files but treats metrics as observation-only', async () => {
    const { controller, boxService, autoResume } = makeHarness()

    await postExec(controller)
    await controller.proxyFiles(activeAuth as never, 'public-box', { url: '/files' } as never, {} as never, jest.fn())
    expect(autoResume.ensureReady).toHaveBeenCalledTimes(2)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)

    autoResume.ensureReady.mockClear()
    boxService.updateLastActivityAt.mockClear()
    await controller.proxyMetrics(
      activeAuth as never,
      'public-box',
      { url: '/metrics' } as never,
      {} as never,
      jest.fn(),
    )
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
    expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
  })

  it('does not proxy when the strict AutoResume gate fails', async () => {
    const { controller, autoResume, proxyHandler } = makeHarness()
    autoResume.ensureReady.mockRejectedValue(new Error('start failed'))

    const error = await postExec(controller).catch((error: unknown) => error)
    expect(error).toMatchObject({ message: 'start failed' })
    expect(hasNoEffect(error)).toBe(false)
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it('does not auto-resume a box whose autoResume switch is off', async () => {
    const { controller, boxService, autoResume } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'started',
      desiredState: 'started',
    })

    await postExec(controller)

    expect(autoResume.ensureReady).not.toHaveBeenCalled()
  })

  it('surfaces suspended-organization failures and never proxies', async () => {
    const { controller, autoResume, proxyHandler } = makeHarness()
    autoResume.ensureReady.mockRejectedValue(new ForbiddenException('Organization is suspended'))

    await expect(postExec(controller)).rejects.toThrow(ForbiddenException)
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  /**
   * The runner lookup is started alongside the resume but must never hold a
   * resume failure hostage: a lookup that never settles (a hung lane behind a
   * stalled runner store) would otherwise keep a request alive past its
   * timeout, since allSettled waits for both.
   */
  it('settles on the resume failure without waiting for a runner lookup that never answers', async () => {
    const { controller, runnerService, autoResume, proxyHandler } = makeHarness()
    autoResume.ensureReady.mockRejectedValue(new ForbiddenException('Organization is suspended'))
    runnerService.findOne.mockReturnValue(new Promise(() => undefined))

    await expect(postExec(controller)).rejects.toThrow(ForbiddenException)
    expect(proxyHandler).not.toHaveBeenCalled()
  })

  it('refreshes activity for the whole lifetime of a file transfer', async () => {
    jest.useFakeTimers()
    const { controller, boxService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      autoStop: 900,
    })
    const res = new EventEmitter()

    await controller.proxyFiles(activeAuth as never, 'public-box', { url: '/files' } as never, res as never, jest.fn())

    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)

    jest.advanceTimersByTime(450_000)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)

    res.emit('close')
  })

  it('keeps the heartbeat below half the autoStop window for a one-second setting', async () => {
    jest.useFakeTimers()
    const { controller, boxService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      autoResume: true,
      autoStop: 1,
    })
    const res = new EventEmitter()

    await controller.proxyFiles(activeAuth as never, 'public-box', { url: '/files' } as never, res as never, jest.fn())
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)

    // autoStop=1 → the heartbeat must fire within the window, not at its end.
    jest.advanceTimersByTime(500)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)

    billingAdmission.replace(['org-1'])
    jest.advanceTimersByTime(1_000)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)
    billingAdmission.replace([])
    jest.advanceTimersByTime(500)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(3)

    res.emit('close')
  })

  it('stops refreshing activity once the transfer completes', async () => {
    jest.useFakeTimers()
    const { controller, boxService } = makeHarness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      autoStop: 900,
    })
    const res = new EventEmitter()

    await controller.proxyFiles(activeAuth as never, 'public-box', { url: '/files' } as never, res as never, jest.fn())
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)

    res.emit('close')
    jest.advanceTimersByTime(900_000)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)
  })

  it.each([['filestore'], null, undefined])(
    'rejects sync exec when runner capabilities are %j',
    async (capabilities) => {
      const { controller, runnerService, proxyHandler } = makeHarness()
      runnerService.findOne.mockResolvedValue({
        apiUrl: 'http://runner.local',
        apiKey: 'runner-key',
        capabilities,
      })

      const refusal = controller.proxyExec(
        activeAuth as never,
        'mybox',
        { method: 'POST', body: { sync: true } } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      expect(await boxApiFailure(refusal)).toMatchObject({ status: 501, response: { code: 'unsupported' } })
      expect(proxyHandler).not.toHaveBeenCalled()
    },
  )

  it('starts the Runner lookup while auto-resume is still pending', async () => {
    const { controller, runnerService, autoResume, proxyHandler } = makeHarness()
    let finishResume!: () => void
    let announceRunner!: () => void
    const runnerStarted = new Promise<void>((resolve) => (announceRunner = resolve))
    autoResume.ensureReady.mockReturnValue(new Promise<void>((resolve) => (finishResume = resolve)))
    runnerService.findOne.mockImplementation(async () => {
      announceRunner()
      return { apiUrl: 'http://runner.local', apiKey: 'runner-key' }
    })
    const req = { method: 'POST', body: {} }
    const res = new EventEmitter()

    const pending = controller.proxyExec(activeAuth as never, 'public-box', req as never, res as never, jest.fn())
    await runnerStarted
    expect(proxyHandler).not.toHaveBeenCalled()
    finishResume()
    await pending
  })

  it('forwards sync exec when runner advertises sync-exec capability', async () => {
    const { controller, runnerService, proxyHandler } = makeHarness()
    runnerService.findOne.mockResolvedValue({
      apiUrl: 'http://runner.local',
      apiKey: 'runner-key',
      capabilities: ['filestore', 'sync-exec'],
    })
    const req = { url: '/api/v1/boxes/public-box/exec', method: 'POST', body: { sync: true } }
    const res = new EventEmitter()
    const next = jest.fn()

    await controller.proxyExec(activeAuth as never, 'public-box', req as never, res as never, next)

    expect(proxyHandler).toHaveBeenCalledWith(req, res, next)
    expect(runnerService.findOne).toHaveBeenCalledTimes(1)
  })
  it.each([undefined, {}, { sync: false }])(
    'forwards async exec (%j) even when runner lacks sync-exec capability',
    async (body) => {
      const { controller, runnerService, proxyHandler } = makeHarness()
      runnerService.findOne.mockResolvedValue({
        apiUrl: 'http://runner.local',
        apiKey: 'runner-key',
        capabilities: ['filestore'],
      })
      const req = { url: '/api/v1/boxes/public-box/exec', method: 'POST', body }
      const res = new EventEmitter()
      const next = jest.fn()

      await controller.proxyExec(activeAuth as never, 'public-box', req as never, res as never, next)

      expect(proxyHandler).toHaveBeenCalledWith(req, res, next)
    },
  )
})

describe('BoxliteProxyController business events', () => {
  // Every business event [message, attributes] logged, in order.
  let events: [string, Record<string, string>][]
  const caller = { userId: 'user-1', role: 'user', email: 'user@boxlite.dev', apiKey: {}, organizationId: 'org-1' }

  function harness() {
    const built = makeHarness()
    built.boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'started',
      desiredState: 'started',
      inboundEnabled: true,
    })
    return built
  }

  const request = (method: string, url: string) => ({ method, url, user: caller, get: () => undefined }) as never
  const response = () => Object.assign(new EventEmitter(), { statusCode: 200, setHeader: jest.fn() })

  function tunnelRequestContext(req: unknown): Context {
    const parameters: Record<string, { index: number; factory?: (data: unknown, execution: unknown) => Context }> =
      Reflect.getMetadata(ROUTE_ARGS_METADATA, BoxliteProxyController, 'proxyNetworkTunnel')
    const parameter = Object.values(parameters).find(({ index, factory }) => index === 3 && factory)
    if (!parameter?.factory) throw new Error('Tunnel context decorator is missing')
    return parameter.factory(undefined, { switchToHttp: () => ({ getRequest: () => req }) })
  }

  beforeEach(() => {
    jest.clearAllMocks()
    events = []
    const record = (message: string, attributes: Record<string, string>) => {
      if (/^(box|tunnel)\./.test(message)) events.push([message, attributes])
    }
    jest.spyOn(Logger.prototype, 'log').mockImplementation(record as never)
    jest.spyOn(Logger.prototype, 'error').mockImplementation(record as never)
  })

  afterEach(() => jest.restoreAllMocks())

  it('records an exec as requested by the caller, then success when the response completes', async () => {
    const { controller } = harness()
    const res = response()

    await controller.proxyExec(activeAuth as never, 'public-box', request('POST', '/exec'), res as never, jest.fn())
    expect(events.map(([message]) => message)).toEqual(['box.exec requested'])

    res.emit('finish')
    res.emit('close')

    expect(events.map(([message]) => message)).toEqual(['box.exec requested', 'box.exec success'])
    for (const [, attributes] of events) {
      expect(attributes).toEqual(
        expect.objectContaining({
          'correlation.id': 'box-uuid',
          'organization.id': 'org-1',
          'actor.kind': 'user',
          'user.id': 'user-1',
          'auth.method': 'api_key',
        }),
      )
    }
  })

  it('records an error status as the exception', async () => {
    const { controller } = harness()
    const res = response()

    await controller.proxyExec(activeAuth as never, 'public-box', request('POST', '/exec'), res as never, jest.fn())
    res.statusCode = 502
    res.emit('finish')

    expect(events[1]).toEqual(['box.exec exception', expect.objectContaining({ 'exception.type': 'http_502' })])
  })

  it('records a sync exec timeout (408) as an exception', async () => {
    const { controller } = harness()
    const res = response()

    await controller.proxyExec(activeAuth as never, 'public-box', request('POST', '/exec'), res as never, jest.fn())
    res.statusCode = 408
    res.emit('finish')

    expect(events.map(([message]) => message)).toEqual(['box.exec requested', 'box.exec exception'])
    expect(events[1][1]).toEqual(expect.objectContaining({ 'exception.type': 'http_408' }))
  })

  it.each(
    [SystemRole.ADMIN, SystemRole.USER].flatMap((role) =>
      ['exec', 'file_upload'].flatMap((operation) =>
        [200, 502].flatMap((status) =>
          ['jwt', 'api_key'].map((authMethod) => [role, operation, status, authMethod] as const),
        ),
      ),
    ),
  )('preserves %s identity for proxied %s status %s with %s', async (role, operation, status, authMethod) => {
    const { controller } = harness()
    const userId = role === SystemRole.ADMIN ? 'admin-1' : 'user-1'
    const auth = { ...activeAuth, ...caller, userId, role, apiKey: authMethod === 'api_key' ? {} : undefined }
    const req = { method: operation === 'exec' ? 'POST' : 'PUT', url: '/operation', user: auth, get: () => undefined }
    const res = response()
    if (operation === 'exec') {
      await controller.proxyExec(auth as never, 'public-box', req as never, res as never, jest.fn())
    } else {
      await controller.proxyFiles(auth as never, 'public-box', req as never, res as never, jest.fn())
    }
    res.statusCode = status
    res.emit('finish')
    res.emit('close')
    expect(events.map(([message]) => message)).toEqual([
      `box.${operation} requested`,
      `box.${operation} ${status < 400 ? 'success' : 'exception'}`,
    ])
    if (status >= 400) expect(events[1][1]['exception.type']).toBe(`http_${status}`)
    for (const [, attributes] of events) {
      expect(attributes).toEqual(
        expect.objectContaining({
          'actor.kind': role,
          'user.id': userId,
          'auth.method': authMethod,
          'organization.id': 'org-1',
          'correlation.id': 'box-uuid',
        }),
      )
    }
  })

  it.each(['closed', 'finished'])('accounts for a response already %s during the box lookup', async (state) => {
    const { controller, boxService } = harness()
    const box = await boxService.findOneByIdOrName()
    let release!: (value: typeof box) => void
    boxService.findOneByIdOrName.mockReturnValue(
      new Promise((resolve) => {
        release = resolve
      }),
    )
    const res = Object.assign(response(), { destroyed: false, writableFinished: false })
    const pending = controller.proxyExec(
      activeAuth as never,
      'public-box',
      request('POST', '/exec'),
      res as never,
      jest.fn(),
    )
    if (state === 'finished') {
      res.writableFinished = true
      res.emit('finish')
    }
    res.destroyed = true
    res.emit('close')
    release(box)
    await pending
    expect(events.map(([message]) => message)).toEqual([
      'box.exec requested',
      state === 'finished' ? 'box.exec success' : 'box.exec exception',
    ])
    if (state === 'closed') expect(events[1][1]['exception.type']).toBe('client_closed')
    res.emit('finish')
    res.emit('close')
    expect(events).toHaveLength(2)
  })

  it('records a client that disconnects before the response completes as client_closed, once', async () => {
    const { controller } = harness()
    const res = response()

    await controller.proxyFiles(activeAuth as never, 'public-box', request('PUT', '/files'), res as never, jest.fn())
    res.emit('close')
    res.emit('finish')

    expect(events).toEqual([
      ['box.file_upload requested', expect.anything()],
      ['box.file_upload exception', expect.objectContaining({ 'exception.type': 'client_closed' })],
    ])
  })

  it('records nothing for reads: downloads and other exec calls', async () => {
    const { controller } = harness()

    await controller.proxyFiles(
      activeAuth as never,
      'public-box',
      request('GET', '/files'),
      response() as never,
      jest.fn(),
    )
    await controller.proxyExec(
      activeAuth as never,
      'public-box',
      request('GET', '/exec'),
      response() as never,
      jest.fn(),
    )

    expect(events).toEqual([])
  })

  it('records a tunnel as requested, then success with its organization', async () => {
    const { controller } = harness()
    const ctx = Context.user({ userId: 'user-1', authMethod: 'jwt' })

    await controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, ctx)

    expect(events.map(([message]) => message)).toEqual(['tunnel.create requested', 'tunnel.create success'])
    expect(events[1][1]).toEqual(
      expect.objectContaining({ 'correlation.id': 'box-uuid', 'organization.id': 'org-1', 'user.id': 'user-1' }),
    )
  })

  it('records a refused tunnel as a conflict', async () => {
    const { controller, boxService } = harness()
    boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      autoResume: false,
      state: 'started',
      desiredState: 'started',
      inboundEnabled: false,
    })

    await expect(
      controller.proxyNetworkTunnel(activeAuth as never, 'public-box', 3000, Context.user()),
    ).rejects.toThrow()

    expect(events[1]).toEqual(['tunnel.create exception', expect.objectContaining({ 'exception.type': 'conflict' })])
  })

  it.each(
    [SystemRole.ADMIN, SystemRole.USER].flatMap((role) =>
      ['jwt', 'api_key'].flatMap((method) => [true, false].map((allowed) => [role, method, allowed] as const)),
    ),
  )('preserves decorated %s tunnel attribution with %s, allowed=%s', async (role, method, allowed) => {
    const { controller, boxService } = harness()
    const box = await boxService.findOneByIdOrName()
    boxService.findOneByIdOrName.mockResolvedValue({ ...box, inboundEnabled: allowed })
    const auth = { ...activeAuth, ...caller, role, apiKey: method === 'api_key' ? {} : undefined }
    const req = {
      user: auth,
      get: (name: string) => (name.toLowerCase() === 'x-boxlite-source' ? 'dashboard' : undefined),
    }
    const ctx = tunnelRequestContext(req)
    const result = controller.proxyNetworkTunnel(auth as never, 'public-box', 3000, ctx)
    if (allowed) await result
    else await expect(result).rejects.toThrow()
    expect(events.map(([message]) => message)).toEqual([
      'tunnel.create requested',
      `tunnel.create ${allowed ? 'success' : 'exception'}`,
    ])
    for (const [, attributes] of events) {
      expect(attributes).toMatchObject({
        'actor.kind': role,
        'user.id': caller.userId,
        'auth.method': method,
        'client.source': 'dashboard',
        'organization.id': 'org-1',
        'correlation.id': 'box-uuid',
      })
    }
  })

  describe('chunked file-uploads proxy', () => {
    const validUploadId = '11111111-2222-4333-8444-555555555555'

    function makeUploadHarness(fileUploadChunksEnabled = true) {
      const runnerHandler = jest.fn()
      const uploadCreateHandler = jest.fn()
      jest
        .mocked(createProxyMiddleware)
        .mockReturnValueOnce(runnerHandler as never)
        .mockReturnValueOnce(uploadCreateHandler as never)
      const boxService = {
        findOneByIdOrName: jest.fn().mockResolvedValue({
          id: 'box-uuid',
          runnerId: 'runner-1',
          autoResume: true,
          state: 'started',
          desiredState: 'started',
        }),
        updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      }
      const runnerService = {
        findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }),
      }
      const autoResume = { ensureReady: jest.fn().mockResolvedValue(undefined) }
      const tunnelService = { prepare: jest.fn(), revoke: jest.fn() }
      const proxyAgents = {
        forTarget: jest.fn(() => ({ pool: 'target' })),
        forTransfer: jest.fn(() => ({ pool: 'transfer' })),
      }
      const organizationService = { assertOrganizationIsNotSuspended: jest.fn() }
      const config = {
        get: jest.fn((key: string) => (key === 'fileUploadChunksEnabled' ? fileUploadChunksEnabled : undefined)),
      }
      const controller = new BoxliteProxyController(
        boxService as never,
        runnerService as never,
        autoResume as never,
        tunnelService as never,
        proxyAgents as never,
        organizationService as never,
        undefined,
        config as never,
      )
      return { controller, boxService, organizationService, runnerHandler, uploadCreateHandler, proxyAgents, config }
    }

    afterEach(() => jest.useRealTimers())

    it('creates exactly two singleton proxies and reuses them across all five upload routes', async () => {
      const { controller, runnerHandler, uploadCreateHandler } = makeUploadHarness()

      expect(createProxyMiddleware).toHaveBeenCalledTimes(2)
      expect(jest.mocked(createProxyMiddleware).mock.calls[0][0].selfHandleResponse).toBe(false)
      expect(jest.mocked(createProxyMiddleware).mock.calls[1][0].selfHandleResponse).toBe(true)

      const auth = { ...activeAuth, userId: 'user-1' }
      const chunkReq = {
        method: 'PATCH',
        params: { boxId: 'mybox', uploadId: validUploadId },
        headers: { 'upload-offset': '0', 'content-length': '4', 'content-type': 'application/octet-stream' },
        rawHeaders: ['Upload-Offset', '0', 'Content-Length', '4', 'Content-Type', 'application/octet-stream'],
      }
      await controller.createFileUpload(
        auth as never,
        { method: 'POST', params: { boxId: 'mybox' }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      await controller.appendFileUploadChunk(auth as never, chunkReq as never, new EventEmitter() as never, jest.fn())
      await controller.getFileUpload(
        auth as never,
        { method: 'GET', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      await controller.completeFileUpload(
        auth as never,
        { method: 'POST', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      await controller.cancelFileUpload(
        auth as never,
        { method: 'DELETE', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )

      expect(createProxyMiddleware).toHaveBeenCalledTimes(2)
      expect(uploadCreateHandler).toHaveBeenCalledTimes(1)
      expect(runnerHandler).toHaveBeenCalledTimes(4)
    })

    it('decorates createFileUpload with Audit and WRITE_BOXES and rejects 501 when disabled', () => {
      const reflector = new Reflector()
      const handler = BoxliteProxyController.prototype.createFileUpload
      expect(reflector.get(AUDIT_CONTEXT_KEY, handler)).toMatchObject({
        action: AuditAction.UPLOAD_FILES,
        targetType: AuditTarget.BOX,
        methods: ['POST'],
        completion: 'response',
      })
      expect(reflector.get(RequiredOrganizationResourcePermissions, handler)).toEqual([
        OrganizationResourcePermission.WRITE_BOXES,
      ])

      const { controller } = makeUploadHarness(false)
      expect(() =>
        controller.createFileUpload(
          { ...activeAuth, userId: 'user-1' } as never,
          { params: { boxId: 'mybox' } } as never,
          new EventEmitter() as never,
          jest.fn(),
        ),
      ).toThrow(expect.objectContaining({ status: 501 }))
    })

    it('strips forged upload headers and injects lowercase auth and upload headers in router', async () => {
      const { controller } = makeUploadHarness()
      const auth = { ...activeAuth, userId: 'user-1' }
      const req = {
        method: 'POST',
        params: { boxId: 'mybox' },
        headers: {
          'X-Boxlite-Upload-Organization': 'evil-org',
          'x-boxlite-upload-principal': 'evil-user',
          'content-type': 'application/json',
        },
      }

      await controller.createFileUpload(auth as never, req as never, new EventEmitter() as never, jest.fn())

      expect(req.headers['X-Boxlite-Upload-Organization']).toBeUndefined()
      expect(req.headers['x-boxlite-upload-principal']).toBeUndefined()
      expect(req.headers['content-type']).toBe('application/json')

      const { router } = jest.mocked(createProxyMiddleware).mock.calls[1][0]
      if (typeof router !== 'function') throw new Error('Expected uploadCreateProxy router')
      const options: Options = { headers: { 'x-existing': '1' } }
      const target = await router(req as never, undefined, options)
      expect(target).toBe('http://runner.local')
      expect(options.headers).toEqual({
        'x-existing': '1',
        authorization: 'Bearer runner-key',
        'x-boxlite-upload-organization': 'org-1',
        'x-boxlite-upload-principal': 'user-1',
      })
    })

    it('routes chunks through forTransfer and skips fixRequestBody only for chunks', async () => {
      const { controller, proxyAgents } = makeUploadHarness()
      const auth = { ...activeAuth, userId: 'user-1' }
      const chunkReq = {
        method: 'PATCH',
        params: { boxId: 'mybox', uploadId: validUploadId },
        headers: { 'upload-offset': '0', 'content-length': '4', 'content-type': 'application/octet-stream' },
        rawHeaders: ['Upload-Offset', '0', 'Content-Length', '4', 'Content-Type', 'application/octet-stream'],
      }
      const createReq = { method: 'POST', params: { boxId: 'mybox' }, headers: {} }
      const completeReq = { method: 'POST', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} }

      await controller.appendFileUploadChunk(auth as never, chunkReq as never, new EventEmitter() as never, jest.fn())
      await controller.createFileUpload(auth as never, createReq as never, new EventEmitter() as never, jest.fn())
      await controller.completeFileUpload(auth as never, completeReq as never, new EventEmitter() as never, jest.fn())

      expect(proxyAgents.forTransfer).toHaveBeenCalledTimes(1)
      expect(proxyAgents.forTarget).toHaveBeenCalledTimes(2)

      const runnerProxyReq = jest.mocked(createProxyMiddleware).mock.calls[0][0].on?.proxyReq
      const createProxyReq = jest.mocked(createProxyMiddleware).mock.calls[1][0].on?.proxyReq
      const outgoing = { setHeader: jest.fn(), once: jest.fn(), prependOnceListener: jest.fn() }

      runnerProxyReq?.(outgoing as never, chunkReq as never, new EventEmitter() as never, {} as never)
      expect(fixRequestBody).not.toHaveBeenCalled()

      createProxyReq?.(outgoing as never, createReq as never, new EventEmitter() as never, {} as never)
      expect(fixRequestBody).toHaveBeenCalledTimes(1)

      runnerProxyReq?.(outgoing as never, completeReq as never, new EventEmitter() as never, {} as never)
      expect(fixRequestBody).toHaveBeenCalledTimes(2)
    })

    it.each([
      ['destroyed', { destroyed: true }],
      ['closed', { closed: true }],
      ['writableEnded', { writableEnded: true }],
      ['writableFinished', { writableFinished: true }],
    ])(
      'does not start an activity heartbeat when the response becomes %s before registration',
      async (state, flags) => {
        jest.useFakeTimers()
        const { controller, boxService, runnerHandler } = makeUploadHarness()
        boxService.findOneByIdOrName.mockResolvedValue({
          id: 'box-uuid',
          organizationId: 'org-1',
          runnerId: 'runner-1',
          autoResume: true,
          autoStop: 10,
          state: 'started',
          desiredState: 'started',
        })
        let notifyActivityStarted!: () => void
        const activityStarted = new Promise<void>((resolve) => {
          notifyActivityStarted = resolve
        })
        let releaseActivity!: () => void
        boxService.updateLastActivityAt.mockImplementationOnce(
          () =>
            new Promise<void>((resolve) => {
              releaseActivity = resolve
              notifyActivityStarted()
            }),
        )

        const auth = { ...activeAuth, userId: 'user-1' }
        const chunkReq = {
          method: 'PATCH',
          params: { boxId: 'mybox', uploadId: validUploadId },
          headers: { 'upload-offset': '0', 'content-length': '4', 'content-type': 'application/octet-stream' },
          rawHeaders: ['Upload-Offset', '0', 'Content-Length', '4', 'Content-Type', 'application/octet-stream'],
        }
        const res = Object.assign(new EventEmitter(), {
          destroyed: false,
          closed: false,
          writableEnded: false,
          writableFinished: false,
        })

        const pending = controller.appendFileUploadChunk(auth as never, chunkReq as never, res as never, jest.fn())
        await activityStarted
        Object.assign(res, flags)
        res.emit(state === 'writableFinished' ? 'finish' : 'close')
        releaseActivity()
        await pending

        expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)
        jest.advanceTimersByTime(15_000)
        expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)
        if (state === 'destroyed' || state === 'writableEnded') {
          expect(runnerHandler).not.toHaveBeenCalled()
        }
      },
    )

    it('keeps the activity heartbeat running for an open chunk upload until the response closes', async () => {
      jest.useFakeTimers()
      const { controller, boxService, runnerHandler } = makeUploadHarness()
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        organizationId: 'org-1',
        runnerId: 'runner-1',
        autoResume: true,
        autoStop: 10,
        state: 'started',
        desiredState: 'started',
      })

      const auth = { ...activeAuth, userId: 'user-1' }
      const chunkReq = {
        method: 'PATCH',
        params: { boxId: 'mybox', uploadId: validUploadId },
        headers: { 'upload-offset': '0', 'content-length': '4', 'content-type': 'application/octet-stream' },
        rawHeaders: ['Upload-Offset', '0', 'Content-Length', '4', 'Content-Type', 'application/octet-stream'],
      }
      const res = Object.assign(new EventEmitter(), {
        destroyed: false,
        closed: false,
        writableEnded: false,
        writableFinished: false,
      })

      await controller.appendFileUploadChunk(auth as never, chunkReq as never, res as never, jest.fn())

      expect(runnerHandler).toHaveBeenCalledTimes(1)
      expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)

      jest.advanceTimersByTime(5_000)
      expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)

      res.emit('close')
      jest.advanceTimersByTime(10_000)
      expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)
    })

    it('checks organization suspension on create, chunk append, and complete but not on GET, HEAD, or DELETE', async () => {
      const { controller, boxService, organizationService, runnerHandler, uploadCreateHandler } = makeUploadHarness()
      organizationService.assertOrganizationIsNotSuspended.mockImplementation(() => {
        throw new ForbiddenException('Organization is suspended')
      })
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: false,
        state: 'started',
        desiredState: 'started',
      })
      const auth = { ...activeAuth, userId: 'user-1', organization: { id: 'org-1', suspended: true } }
      const createReq = { method: 'POST', params: { boxId: 'mybox' }, headers: {} }
      const chunkReq = {
        method: 'PATCH',
        params: { boxId: 'mybox', uploadId: validUploadId },
        headers: { 'upload-offset': '0', 'content-length': '4', 'content-type': 'application/octet-stream' },
        rawHeaders: ['Upload-Offset', '0', 'Content-Length', '4', 'Content-Type', 'application/octet-stream'],
      }
      const completeReq = { method: 'POST', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} }

      expect(() =>
        controller.createFileUpload(auth as never, createReq as never, new EventEmitter() as never, jest.fn()),
      ).toThrow(ForbiddenException)
      expect(() =>
        controller.appendFileUploadChunk(auth as never, chunkReq as never, new EventEmitter() as never, jest.fn()),
      ).toThrow(ForbiddenException)
      expect(() =>
        controller.completeFileUpload(auth as never, completeReq as never, new EventEmitter() as never, jest.fn()),
      ).toThrow(ForbiddenException)
      expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(uploadCreateHandler).not.toHaveBeenCalled()
      expect(runnerHandler).not.toHaveBeenCalled()

      await controller.getFileUpload(
        auth as never,
        { method: 'GET', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      await controller.getFileUpload(
        auth as never,
        { method: 'HEAD', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      await controller.cancelFileUpload(
        auth as never,
        { method: 'DELETE', params: { boxId: 'mybox', uploadId: validUploadId }, headers: {} } as never,
        new EventEmitter() as never,
        jest.fn(),
      )
      expect(runnerHandler).toHaveBeenCalledTimes(3)
    })
  })
})
