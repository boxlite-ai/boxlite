/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import type { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { randomUUID } from 'node:crypto'
import type { AddressInfo } from 'node:net'
import { ApiKeyService } from '../../api-key/api-key.service'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { AuditInterceptor } from '../../audit/interceptors/audit.interceptor'
import { AuditService } from '../../audit/services/audit.service'
import { ApiKeyStrategy } from '../../auth/api-key.strategy'
import { JwtStrategy } from '../../auth/jwt.strategy'
import { LoginEventRecorder } from '../../auth/login-event.recorder'
import { ProtectedJobQueue } from '../../box/services/protected-job-queue.service'
import { RunnerService } from '../../box/services/runner.service'
import { TypedConfigService } from '../../config/typed-config.service'
import { RegionService } from '../../region/services/region.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { UserService } from '../../user/user.service'
import { AdminRunnerController } from './runner.controller'

describe('Runner rollout hold HTTP boundary', () => {
  let app: INestApplication
  let route: string
  const id = randomUUID()
  const adminToken = randomUUID()
  const userToken = randomUUID()
  const runnerToken = randomUUID()
  const usersByToken = new Map<string, SystemRole>([
    [adminToken, SystemRole.ADMIN],
    [userToken, SystemRole.USER],
  ])
  const runners = {
    getProxyRolloutHold: jest.fn().mockResolvedValue({ held: true, unschedulable: false, revision: '111' }),
    updateProxyRolloutHold: jest.fn().mockResolvedValue(true),
    findByApiKey: jest.fn(async (token: string) => (token === runnerToken ? { id } : null)),
  }
  const protectedJobs = { ensureDowngradeReady: jest.fn().mockResolvedValue(undefined) }
  const audit = {
    createLog: jest.fn().mockResolvedValue({ id: 'audit' }),
    updateLog: jest.fn().mockResolvedValue(undefined),
  }

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [AdminRunnerController],
      providers: [
        ApiKeyStrategy,
        AuditInterceptor,
        { provide: AuditService, useValue: audit },
        { provide: ProtectedJobQueue, useValue: protectedJobs },
        { provide: LoginEventRecorder, useValue: { recordFirstUse: async () => {} } },
        {
          provide: JwtStrategy,
          inject: [UserService, TypedConfigService, LoginEventRecorder],
          useFactory: (users: UserService, config: TypedConfigService, loginEvents: LoginEventRecorder) =>
            new JwtStrategy(
              { jwksUri: 'https://fixture.invalid/jwks', audience: 'fixture', issuer: 'fixture' },
              users,
              config,
              loginEvents,
            ),
        },
        { provide: RunnerService, useValue: runners },
        { provide: RegionService, useValue: { findOneByProxyApiKey: async () => null } },
        { provide: TypedConfigService, useValue: { get: () => undefined } },
        { provide: getRedisConnectionToken(), useValue: { get: async () => null, setex: async () => {} } },
        {
          provide: ApiKeyService,
          useValue: {
            getApiKeyByValue: async (token: string) => {
              const userId = usersByToken.get(token)
              if (!userId) throw new Error('Unknown fixture credential')
              return { userId, organizationId: id, name: 'fixture', permissions: [] }
            },
            updateLastUsedAt: async () => {},
          },
        },
        {
          provide: UserService,
          useValue: { findOne: async (role: SystemRole) => ({ id: role, role, email: `${role}@fixture.invalid` }) },
        },
      ],
    }).compile()
    app = module.createNestApplication({ logger: false })
    app.setGlobalPrefix('api')
    app.useGlobalInterceptors(module.get(AuditInterceptor))
    await app.listen(0, '127.0.0.1')
    route = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/admin/runners/${id}/proxy-rollout-hold`
  })

  afterAll(async () => app?.close())
  beforeEach(() => jest.clearAllMocks())

  const request = (method: 'GET' | 'PATCH', token?: string, body?: object) =>
    fetch(route, {
      method,
      headers: { 'Content-Type': 'application/json', ...(token ? { Authorization: `Bearer ${token}` } : {}) },
      body: body === undefined ? undefined : JSON.stringify(body),
    })

  it('lets a stage admin review and release the exact scheduling revision', async () => {
    const review = await request('GET', adminToken)
    expect(review.status).toBe(200)
    expect(await review.json()).toEqual({ held: true, unschedulable: false, revision: '111' })
    const release = await request('PATCH', adminToken, { held: false, revision: '111' })
    expect(release.status).toBe(200)
    expect(await release.json()).toEqual({ changed: true })
    expect(runners.getProxyRolloutHold).toHaveBeenCalledWith(id)
    expect(runners.updateProxyRolloutHold).toHaveBeenCalledWith(id, false, '111', false)
    expect(audit.createLog).toHaveBeenCalledWith(
      expect.objectContaining({
        action: AuditAction.UPDATE_SCHEDULING,
        targetType: AuditTarget.RUNNER,
        targetId: id,
        actorId: SystemRole.ADMIN,
        metadata: { body: { proxyRolloutHold: true, held: false, legacy: false, revision: '111' } },
      }),
      5000,
    )
    expect(audit.updateLog).toHaveBeenCalledWith(
      'audit',
      expect.objectContaining({ statusCode: 200, targetId: id }),
      5000,
    )
  })

  it.each([false, true])('audits holding a Runner with legacy handoff set to %s', async (legacy) => {
    const response = await request('PATCH', adminToken, { held: true, ...(legacy ? { legacy } : {}) })
    expect(response.status).toBe(200)
    expect(audit.createLog).toHaveBeenCalledWith(
      expect.objectContaining({ targetId: id, metadata: { body: { proxyRolloutHold: true, held: true, legacy } } }),
      5000,
    )
    expect(audit.createLog.mock.invocationCallOrder[0]).toBeLessThan(
      runners.updateProxyRolloutHold.mock.invocationCallOrder[0],
    )
    expect(protectedJobs.ensureDowngradeReady).toHaveBeenCalledTimes(Number(legacy))
  })

  it('refuses scheduling changes when the audit record cannot be created', async () => {
    audit.createLog.mockRejectedValueOnce(new Error('fixture audit storage failure'))
    const response = await request('PATCH', adminToken, { held: true, legacy: true })
    expect(response.status).toBe(500)
    expect(protectedJobs.ensureDowngradeReady).not.toHaveBeenCalled()
    expect(runners.updateProxyRolloutHold).not.toHaveBeenCalled()
  })

  it.each([
    ['a user API key', userToken, 403],
    ['a Runner API key', runnerToken, 403],
    ['an anonymous caller', undefined, 401],
  ])('denies %s at both protected routes', async (_caller, token, status) => {
    expect((await request('GET', token)).status).toBe(status)
    expect((await request('PATCH', token, { held: true })).status).toBe(status)
    expect(runners.getProxyRolloutHold).not.toHaveBeenCalled()
    expect(runners.updateProxyRolloutHold).not.toHaveBeenCalled()
    expect(audit.createLog).not.toHaveBeenCalled()
  })
})
