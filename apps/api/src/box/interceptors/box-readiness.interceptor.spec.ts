/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { INestApplication, Logger, RequestTimeoutException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { EventEmitter } from 'node:events'
import { AddressInfo } from 'node:net'
import { Reflector } from '@nestjs/core'
import { lastValueFrom, Subject } from 'rxjs'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { BoxUsageService } from '../../usage/services/box-usage.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { BoxliteBoxController } from '../../boxlite-rest/boxlite-box.controller'
import { CommerceBoxLimitService } from '../../boxlite-rest/commerce-box-limit.service'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { subscribeBusinessEvents } from '../../common/utils/business-event.util'
import { captureRequestTiming, requestTiming } from '../../common/utils/request-timing.util'
import { BoxService } from '../services/box.service'
import { BoxStateWaiterService } from '../services/box-state-waiter.service'
import { CheckpointRecoverService } from '../services/checkpoint-recover.service'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxReadinessInterceptor } from './box-readiness.interceptor'

describe('Cloud readiness metrics at actual REST routes', () => {
  const organization = { id: 'org-1' }
  const started = {
    id: 'box-1',
    organizationId: organization.id,
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
  }
  let app: INestApplication
  let observed: Readonly<Record<string, string>>[]
  let dispose: () => void
  let allow: boolean
  let arrivals: string[]
  let boxService: {
    create: jest.Mock
    findOneByIdOrName: jest.Mock
    start: jest.Mock
    toBoxDto: jest.Mock
    assertCommerciallyAdmitted: BoxService['assertCommerciallyAdmitted']
  }
  let waiter: { waitForStarted: jest.Mock }

  beforeEach(async () => {
    jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    allow = true
    arrivals = []
    observed = []
    dispose = subscribeBusinessEvents((event) => {
      if (event['event.name'].startsWith('cloud.')) observed.push(event)
    })
    boxService = {
      create: jest.fn().mockResolvedValue({ ...started, state: BoxState.CREATING }),
      findOneByIdOrName: jest
        .fn()
        .mockResolvedValue({ ...started, state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED }),
      start: jest.fn().mockResolvedValue({ ...started, state: BoxState.STARTING }),
      toBoxDto: jest.fn(async (box) => box),
      assertCommerciallyAdmitted: BoxService.prototype.assertCommerciallyAdmitted,
    }
    waiter = { waitForStarted: jest.fn().mockResolvedValue(started) }
    const module = await Test.createTestingModule({
      controllers: [BoxliteBoxController],
      providers: [
        { provide: BoxService, useValue: boxService },
        { provide: BoxStateWaiterService, useValue: waiter },
        { provide: CommerceBoxLimitService, useValue: { resolveMaxCreatedBoxes: async () => undefined } },
        { provide: CheckpointRecoverService, useValue: { createBox: async () => started } },
        { provide: BoxUsageService, useValue: {} },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context) => {
          arrivals.push(requestTiming(context.switchToHttp().getRequest()).requestedAt.toISOString())
          context.switchToHttp().getRequest().user = {
            role: SystemRole.USER,
            userId: 'user-1',
            organizationId: organization.id,
            organization,
          }
          return allow
        },
      })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    app.use(captureRequestTiming)
    await app.listen(0, '127.0.0.1')
  })

  afterEach(async () => {
    await app?.close()
    dispose()
    jest.restoreAllMocks()
  })

  function post(path: string, body: unknown = {}): Promise<Response> {
    const address = app.getHttpServer().address() as AddressInfo
    return fetch('http://127.0.0.1:' + address.port + path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    })
  }

  it.each(['/api/v1/boxes', '/api/v1/cloud/boxes'])(
    'records create readiness at %s without a PostHog configuration',
    async (path) => {
      const response = await post(path)
      expect(response.status).toBe(201)
      expect((await response.json()).status).toBe('running')
      expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'success'])
      expect(observed[0]['operation.id']).toBe(observed[1]['operation.id'])
      expect(observed[0]['operation.requested_at']).toBe(arrivals[0])
      expect(observed[1]).toMatchObject({
        'event.name': 'cloud.box.create',
        'operation.result': 'success',
        'operation.scope': 'rest_api',
        'box.id': started.id,
        'organization.id': organization.id,
        'user.id': 'user-1',
      })
      expect(Number(observed[1]['operation.duration_ms'])).toBeGreaterThanOrEqual(0)
    },
  )

  it('carries the requested box dimensions on both create observations', async () => {
    await post('/api/v1/boxes', { cpus: 4, memory_mib: 2048, disk_size_gb: 20 })
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'success'])
    const expected = { 'box.cpus': '4', 'box.memory_mib': '2048', 'box.disk_size_gb': '20' }
    for (const event of observed) {
      expect(event).toMatchObject(expected)
    }
  })

  it('keeps refused creates honest about requested dimensions while dropping non-numeric values', async () => {
    const response = await post('/api/v1/boxes', { cpus: 'four', memory_mib: 2048, unexpected: 'private-value' })
    expect(response.status).toBe(400)
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'exception'])
    expect(observed[1]).toMatchObject({ 'operation.result': 'user_error' })
    for (const event of observed) {
      expect(event).toMatchObject({ 'box.memory_mib': '2048' })
      expect(event).not.toHaveProperty(['box.cpus'])
    }
    expect(JSON.stringify(observed)).not.toContain('private-value')
  })

  it('carries no requested dimensions on start observations even when the body names them', async () => {
    const response = await post('/api/v1/boxes/box-1/start', { cpus: 4, memory_mib: 2048 })
    expect(response.status).toBe(201)
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'success'])
    for (const event of observed) {
      expect(event).not.toHaveProperty(['box.cpus'])
      expect(event).not.toHaveProperty(['box.memory_mib'])
      expect(event).not.toHaveProperty(['box.disk_size_gb'])
    }
  })

  it('includes a checkpoint readiness failure in service failures while returning the admitted Box ID', async () => {
    waiter.waitForStarted.mockRejectedValue(new BoxReadinessError({ errorReason: 'restore failed' }))
    const response = await post('/api/v1/boxes', { checkpoint_id: 'checkpoint-1' })
    expect(response.status).toBe(500)
    expect(await response.json()).toMatchObject({ boxId: started.id })
    expect(observed[1]).toMatchObject({ 'event.name': 'cloud.box.create', 'operation.result': 'service_error' })
  })

  it('waits for readiness before recording terminal success', async () => {
    let release!: (box: typeof started) => void
    let entered!: () => void
    const waiting = new Promise<void>((resolve) => {
      entered = resolve
    })
    waiter.waitForStarted.mockImplementation(() => {
      entered()
      return new Promise((resolve) => {
        release = resolve
      })
    })
    const pending = post('/api/v1/boxes')
    try {
      await waiting
      expect(observed.map((event) => event['event.outcome'])).toEqual(['requested'])
    } finally {
      release(started)
    }
    expect((await pending).status).toBe(201)
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'success'])
  })

  it.each(['already started', 'waiter'])('excludes response enrichment after %s confirms readiness', async (path) => {
    let now = 100
    const clock = jest.spyOn(performance, 'now').mockImplementation(() => now)
    try {
      boxService.findOneByIdOrName.mockResolvedValue(started)
      boxService.start.mockImplementation(async () => {
        now += 25
        return started
      })
      boxService.toBoxDto.mockImplementation(async (box) => {
        now += 800
        return box
      })
      let subscriber: EventEmitter | undefined
      let service: BoxStateWaiterService | undefined
      if (path === 'waiter') {
        boxService.create.mockImplementation(async () => {
          now += 25
          return { ...started, state: BoxState.CREATING }
        })
        // The controller hands the CREATING snapshot to the waiter, so the real
        // service goes through its subscription path; deliver the started event.
        const stub = new EventEmitter() as any
        stub.status = 'ready'
        stub.connect = jest.fn().mockResolvedValue(undefined)
        stub.subscribe = jest.fn().mockResolvedValue(1)
        stub.ping = jest.fn().mockResolvedValue('PONG')
        stub.disconnect = jest.fn()
        subscriber = stub
        service = new BoxStateWaiterService(
          boxService as never,
          { duplicate: () => stub } as never,
          {
            get: () => false,
          } as never,
        )
        waiter.waitForStarted.mockImplementation(service.waitForStarted.bind(service))
      }
      const pending = post(path === 'waiter' ? '/api/v1/boxes' : '/api/v1/boxes/box-1/start')
      if (path === 'waiter') {
        await new Promise((resolve) => setImmediate(resolve))
        subscriber!.emit(
          'message',
          BOX_EVENT_CHANNEL,
          JSON.stringify({ box: { id: started.id, state: BoxState.STARTED } }),
        )
      }
      const response = await pending
      service?.onModuleDestroy()
      expect(response.status).toBe(201)
      expect((await response.json()).status).toBe('running')
      expect(Number(observed[1]['operation.duration_ms'])).toBe(25)
    } finally {
      clock.mockRestore()
    }
  })

  it('records separate attempts for concurrent starts of the same Box', async () => {
    const responses = await Promise.all([post('/api/v1/boxes/box-1/start'), post('/api/v1/boxes/box-1/start')])
    expect(responses.map((response) => response.status)).toEqual([201, 201])
    const attempts = observed.filter((event) => event['event.outcome'] === 'requested')
    expect(attempts).toHaveLength(2)
    expect(attempts[0]['operation.id']).not.toBe(attempts[1]['operation.id'])
    for (const attempt of attempts) {
      expect(
        observed
          .filter((event) => event['operation.id'] === attempt['operation.id'])
          .map((event) => event['event.outcome']),
      ).toEqual(['requested', 'success'])
    }
  })

  it('refuses an in-progress start that has not cleared admission without waiting', async () => {
    boxService.findOneByIdOrName.mockResolvedValue({
      ...started,
      state: BoxState.STARTING,
      creationAdmission: BoxCreationAdmission.PENDING,
    })
    expect((await post('/api/v1/boxes/box-1/start')).status).toBe(409)
    expect(waiter.waitForStarted).not.toHaveBeenCalled()
    expect(boxService.start).not.toHaveBeenCalled()
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'exception'])
    expect(observed[1]).toMatchObject({
      'event.name': 'cloud.box.start',
      'operation.result': 'user_error',
      'box.id': started.id,
    })
  })

  it.each([
    [new RequestTimeoutException('private-timeout'), 408, 'timeout'],
    [new BoxReadinessError({ errorReason: 'private-runtime-error' }), 500, 'service_error'],
    [new Error('private-database-error'), 500, 'service_error'],
  ])('preserves the HTTP failure and records a sanitized category: %s', async (error, status, result) => {
    waiter.waitForStarted.mockRejectedValue(error)
    expect((await post('/api/v1/boxes')).status).toBe(status)
    expect(observed[1]).toMatchObject({ 'operation.result': result, 'box.id': started.id })
    expect(JSON.stringify(observed)).not.toContain('private-')
  })

  it('separates validation refusals from service failures', async () => {
    expect((await post('/api/v1/boxes', { unexpected: 'private-value' })).status).toBe(400)
    expect(boxService.create).not.toHaveBeenCalled()
    expect(observed[1]['operation.result']).toBe('user_error')
    expect(observed[1]).not.toHaveProperty(['box.id'])
    expect(JSON.stringify(observed)).not.toContain('private-value')
  })

  it('excludes requests refused by guards before interception', async () => {
    allow = false
    expect((await post('/api/v1/boxes')).status).toBe(403)
    expect(observed).toEqual([])
  })

  it('records cancellation once when the handler observable is unsubscribed', () => {
    const request = { user: { userId: 'user-1', organizationId: organization.id }, get: () => undefined }
    const context = {
      getHandler: () => BoxliteBoxController.prototype.createBox,
      switchToHttp: () => ({ getRequest: () => request }),
    }
    const stream = new Subject<unknown>()
    const subscription = new BoxReadinessInterceptor(new Reflector())
      .intercept(context as never, { handle: () => stream })
      .subscribe()
    subscription.unsubscribe()
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'exception'])
    expect(observed[1]['operation.result']).toBe('cancelled')
  })

  it('accounts for a synchronous handler error without changing its identity', async () => {
    const failure = new Error('private-handler-error')
    const request = { user: { userId: 'user-1', organizationId: organization.id }, get: () => undefined }
    const context = {
      getHandler: () => BoxliteBoxController.prototype.createBox,
      switchToHttp: () => ({ getRequest: () => request }),
    }
    const stream = new BoxReadinessInterceptor(new Reflector()).intercept(context as never, {
      handle: () => {
        throw failure
      },
    })
    await expect(lastValueFrom(stream)).rejects.toBe(failure)
    expect(observed[1]['operation.result']).toBe('service_error')
  })
})
