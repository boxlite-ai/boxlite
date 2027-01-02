import { Logger, INestApplication } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { RequestReplayInterceptor } from '../../boxlite-rest/request-replay.interceptor'
import { ReplayResponse } from '../../boxlite-rest/box-request-replay.service'
import { Test } from '@nestjs/testing'
import { VolumeController } from './volume.controller'
import { BoxliteVolumeController } from '../../boxlite-rest/boxlite-volume.controller'
import { Volume } from '../entities/volume.entity'
import { VolumeService } from '../services/volume.service'
import { VolumeState } from '../enums/volume-state.enum'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { VolumeAccessGuard } from '../guards/volume-access.guard'
import { billingAdmission } from '../services/billing-admission'
import { AllExceptionsFilter } from '../../filters/all-exceptions.filter'

describe('Volume HTTP admission and caller attribution', () => {
  let app: INestApplication | undefined
  afterEach(async () => {
    billingAdmission.replace([])
    await app?.close()
    jest.restoreAllMocks()
  })

  async function listen(
    service: Pick<VolumeService, 'create' | 'waitForReady'>,
    role: string,
    replay?: RequestReplayInterceptor,
  ) {
    const module = Test.createTestingModule({
      controllers: [VolumeController, BoxliteVolumeController],
      providers: [{ provide: VolumeService, useValue: service }],
    })
    // Authentication is stubbed; decorator, controller and shared event service run unchanged.
    module.overrideGuard(CombinedAuthGuard).useValue({
      canActivate: (context) => {
        context.switchToHttp().getRequest().user = {
          userId: role === 'admin' ? 'admin-1' : 'user-1',
          role,
          apiKey: {},
          organizationId: 'org-1',
          organization: { id: 'org-1' },
        }
        return true
      },
    })
    for (const guard of [OrganizationResourceActionGuard, AuthenticatedRateLimitGuard, VolumeAccessGuard]) {
      module.overrideGuard(guard).useValue({ canActivate: () => true })
    }
    app = (await module.compile()).createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalFilters(new AllExceptionsFilter({} as never))
    if (replay) app.useGlobalInterceptors(replay)
    await app.listen(0, '127.0.0.1')
    return app.getUrl()
  }

  it.each(
    ['admin', 'user'].flatMap((role) =>
      ['create', 'delete'].flatMap((operation) =>
        ['/api/volumes', '/api/v1/volumes', '/api/v1/default/volumes'].map(
          (route) => [role, operation, route] as const,
        ),
      ),
    ),
  )('records the %s actor for %s through UserContext at %s', async (role, operation, route) => {
    const events: Array<Record<string, string>> = []
    jest.spyOn(Logger.prototype, 'log').mockImplementation((_message, attributes) => {
      if (attributes?.['event.name']?.startsWith('volume.')) events.push(attributes)
    })
    let stored: Volume | undefined =
      operation === 'delete'
        ? Object.assign(new Volume(), {
            id: 'volume-1',
            organizationId: 'org-1',
            name: 'workspace',
            state: VolumeState.READY,
            createdAt: new Date(),
            updatedAt: new Date(),
          })
        : undefined
    const repository = {
      findOne: jest.fn(async ({ where }) => (where.id && stored?.id === where.id ? stored : null)),
      save: jest.fn(async (volume: Volume) => {
        const saved = Object.assign(volume, { createdAt: new Date(), updatedAt: new Date() })
        // Model worker completion at the IO boundary: the stored row moves on, the request's copy does not.
        stored = Object.assign(new Volume(), saved)
        if (stored.state === VolumeState.PENDING_CREATE) stored.state = VolumeState.READY
        return saved
      }),
    }
    const query = {
      where: jest.fn().mockReturnThis(),
      andWhere: jest.fn().mockReturnThis(),
      select: jest.fn().mockReturnThis(),
      getOne: jest.fn().mockResolvedValue(null),
    }
    const service = new VolumeService(
      repository as never,
      { createQueryBuilder: () => query } as never,
      { assertOrganizationIsNotSuspended: jest.fn() } as never,
      { get: () => 'gcs' } as never,
      {} as never,
      {} as never,
    )
    const create = jest.spyOn(service, 'create')
    const url = (await listen(service, role)) + route
    billingAdmission.replace(['org-1'])
    if (operation === 'create') {
      for (const storageBackend of ['standard', 'performance']) {
        const denied = await fetch(url, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name: 'workspace', storageBackend }),
        })
        expect(denied.status).toBe(403)
        expect(await denied.json()).toMatchObject({
          path: route,
          statusCode: 403,
          error: 'Forbidden',
          code: 'insufficient_balance',
          message: 'Insufficient balance. Top up your organization to continue.',
        })
      }
      expect(repository.save).not.toHaveBeenCalled()
      billingAdmission.replace([])
      // The name lookup runs after ingress and before VolumeService saves the accepted request.
      repository.findOne.mockImplementationOnce(async () => {
        billingAdmission.replace(['org-1'])
        return null
      })
    }
    const admission = jest.spyOn(billingAdmission, 'isBlocked')
    const response = await fetch(url + (operation === 'delete' ? '/volume-1' : ''), {
      method: operation === 'delete' ? 'DELETE' : 'POST',
      headers: { 'Content-Type': 'application/json', 'X-BoxLite-Source': 'dashboard' },
      ...(operation === 'create' ? { body: JSON.stringify({ name: 'workspace' }) } : {}),
    })
    if (operation === 'create') expect(response.status).toBe(route === '/api/volumes' ? 200 : 201)
    else expect(response.ok).toBe(true)
    expect(events.map((event) => event['event.outcome'])).toEqual(['requested'])
    expect(stored).toBeDefined()
    if (operation === 'create') {
      expect((await response.json()).id).toBe(stored!.id)
      expect(admission).toHaveBeenCalledTimes(1)
      const next = await fetch(url, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: 'second' }),
      })
      expect(next.status).toBe(403)
      expect(await next.json()).toMatchObject({ code: 'insufficient_balance' })
      expect(create).toHaveBeenCalledTimes(1)
      expect(repository.save).toHaveBeenCalledTimes(1)
    }
    for (const event of events)
      expect(event).toMatchObject({
        'event.name': 'volume.' + operation,
        'correlation.id': stored!.id,
        'user.id': role === 'admin' ? 'admin-1' : 'user-1',
        'actor.kind': role,
        'auth.method': 'api_key',
        'client.source': 'dashboard',
      })
  })

  it('completes creation and replay when the balance changes during each keyed lookup', async () => {
    const volume = Object.assign(new Volume(), {
      id: randomUUID(),
      name: 'workspace',
      state: VolumeState.READY,
      createdAt: new Date(),
      updatedAt: new Date(),
    })
    const service = { create: jest.fn().mockResolvedValue(volume), waitForReady: jest.fn().mockResolvedValue(volume) }
    const complete = jest.fn<Promise<void>, [ReplayResponse]>().mockResolvedValue(undefined)
    const session = jest.fn().mockImplementationOnce(async () => {
      billingAdmission.replace(['org-1'])
      return { complete, markUnknown: jest.fn(), heartbeat: jest.fn() }
    })
    const url = (await listen(service, 'user', new RequestReplayInterceptor({ session } as never))) + '/api/v1/volumes'
    const headers = { 'Content-Type': 'application/json', 'Idempotency-Key': randomUUID() }
    const send = () => fetch(url, { method: 'POST', headers, body: JSON.stringify({ name: volume.name }) })

    const first = await send()
    expect(first.status).toBe(201)
    const created = await first.json()
    expect(complete).toHaveBeenCalledTimes(1)
    billingAdmission.replace([])
    session.mockImplementationOnce(async () => {
      billingAdmission.replace(['org-1'])
      return { response: complete.mock.calls[0][0] }
    })
    const replay = await send()
    expect(replay.status).toBe(201)
    expect(await replay.json()).toEqual(created)
    const refused = await send()
    expect(refused.status).toBe(403)
    expect(await refused.json()).toMatchObject({ code: 'insufficient_balance' })
    expect(session).toHaveBeenCalledTimes(2)
    expect(service.create).toHaveBeenCalledTimes(1)
  })
})
