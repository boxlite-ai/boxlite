import { ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { AddressInfo } from 'node:net'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { OrganizationService } from '../../organization/services/organization.service'
import { BoxRepository } from '../repositories/box.repository'
import { BoxLogController } from './box-log.controller'

describe('BoxLogController', () => {
  let app: INestApplication
  let base: string

  const boxA = 'BoxA12345678'
  const boxB = 'BoxB12345678'
  const boxOtherRunner = 'BoxC12345678'

  let boxesData = [
    { id: boxA, organizationId: 'org-enabled', runnerId: 'runner-1' },
    { id: boxB, organizationId: 'org-disabled', runnerId: 'runner-1' },
    { id: boxOtherRunner, organizationId: 'org-enabled', runnerId: 'runner-2' },
  ]
  let enabledOrgs = new Set(['org-enabled'])

  const boxRepo = {
    find: jest.fn(async ({ where }: any) => {
      const wantedIds = new Set<string>(where.id?.value ?? [])
      return boxesData.filter((b) => b.runnerId === where.runnerId && wantedIds.has(b.id))
    }),
  }

  const orgService = {
    findRuntimeLogsEnabledIds: jest.fn(async (ids: string[]) => new Set(ids.filter((id) => enabledOrgs.has(id)))),
  }

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [BoxLogController],
      providers: [
        { provide: BoxRepository, useValue: boxRepo },
        { provide: OrganizationService, useValue: orgService },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(ctx: ExecutionContext) {
          const req = ctx.switchToHttp().getRequest()
          const runnerId = req.headers['x-test-runner-id']
          if (!runnerId) throw new UnauthorizedException()
          req.user = { runnerId }
          req.runnerContext = { runnerId }
          return true
        },
      })
      .overrideGuard(RunnerAuthGuard)
      .useValue({ canActivate: () => true })
      .compile()

    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0)
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/runners/me/box-log-owners`
  })

  afterAll(async () => app?.close())

  beforeEach(() => {
    enabledOrgs = new Set(['org-enabled'])
    boxesData = [
      { id: boxA, organizationId: 'org-enabled', runnerId: 'runner-1' },
      { id: boxB, organizationId: 'org-disabled', runnerId: 'runner-1' },
      { id: boxOtherRunner, organizationId: 'org-enabled', runnerId: 'runner-2' },
    ]
  })

  const post = (body: unknown, runnerId: string | undefined = 'runner-1') =>
    fetch(base, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...(runnerId ? { 'x-test-runner-id': runnerId } : {}) },
      body: JSON.stringify(body),
    })

  it('returns authoritative organizationId only for owned boxes with runtime logs enabled', async () => {
    const res = await post([boxA, boxB, boxOtherRunner])
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({ [boxA]: { organizationId: 'org-enabled' } })
  })

  it('immediately drops boxes when organization disables runtime logs', async () => {
    enabledOrgs = new Set()
    const res = await post([boxA])
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({})
  })

  it('rejects unauthenticated and invalid payloads', async () => {
    expect((await post([boxA], '')).status).toBe(401)
    expect((await post([])).status).toBe(400)
    expect((await post('not-an-array')).status).toBe(400)
  })
})
