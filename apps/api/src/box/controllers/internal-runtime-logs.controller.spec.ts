import { ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRepositoryToken } from '@nestjs/typeorm'
import { AddressInfo } from 'node:net'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { OtelCollectorGuard } from '../../auth/otel-collector.guard'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { OrganizationService } from '../../organization/services/organization.service'
import { Box } from '../entities/box.entity'
import { RunnerService } from '../services/runner.service'
import { InternalRuntimeLogsController } from './internal-runtime-logs.controller'

describe('InternalRuntimeLogsController', () => {
  let app: INestApplication
  let base: string

  const runnerA = { id: 'runner-a' }
  const runnerB = { id: 'runner-b' }
  let boxRecord: Partial<Box> | null = null
  let orgPolicy = { mainLogsEnabled: true, execLogsEnabled: false }
  let orgOtel: { endpoint: string; headers?: Record<string, string> } | null = null

  const runnerService = {
    findByApiKey: jest.fn(async (token: string) => {
      if (token === 'token-a') return runnerA
      if (token === 'token-b') return runnerB
      return null
    }),
  }

  const boxRepo = {
    findOne: jest.fn(async ({ where: { id } }) => (boxRecord && boxRecord.id === id ? boxRecord : null)),
  }

  const orgService = {
    readRuntimeLogsPolicy: jest.fn(async () => orgPolicy),
    getOtelConfigByOrganizationId: jest.fn(async () => orgOtel),
  }

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [InternalRuntimeLogsController],
      providers: [
        OtelCollectorGuard,
        SystemActionGuard,
        { provide: RunnerService, useValue: runnerService },
        { provide: getRepositoryToken(Box), useValue: boxRepo },
        { provide: OrganizationService, useValue: orgService },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          const req = context.switchToHttp().getRequest()
          const role = req.headers['x-test-role']
          if (!role) throw new UnauthorizedException()
          req.user = { role }
          return true
        },
      })
      .compile()

    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0)
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/internal/runtime-logs/authorize`
  })

  afterAll(async () => app?.close())

  beforeEach(() => {
    boxRecord = {
      id: 'box-1',
      organizationId: 'org-1',
      runnerId: 'runner-a',
      lastLogRunnerId: 'runner-a',
      logEpoch: 3,
      updatedAt: new Date(),
    }
    orgPolicy = { mainLogsEnabled: true, execLogsEnabled: false }
    orgOtel = { endpoint: 'https://customer.otel.example', headers: { Authorization: 'Bearer secret' } }
  })

  const post = (body: unknown, role = 'otel-collector') =>
    fetch(base, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...(role ? { 'x-test-role': role } : {}) },
      body: JSON.stringify(body),
    })

  it('authorizes active owner with current epoch and returns trusted org and OTel config', async () => {
    const res = await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 3 })
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({
      organizationId: 'org-1',
      boxId: 'box-1',
      runnerId: 'runner-a',
      epoch: 3,
      mainLogsEnabled: true,
      execLogsEnabled: false,
      otelConfig: { endpoint: 'https://customer.otel.example', headers: { Authorization: 'Bearer secret' } },
    })
  })

  it('allows previous epoch within 60s tail grace on same runner, rejects older or foreign epochs', async () => {
    const graceRes = await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 2 })
    expect(graceRes.status).toBe(200)

    const staleRes = await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 1 })
    expect(staleRes.status).toBe(409)

    boxRecord!.updatedAt = new Date(Date.now() - 120_000)
    const expiredGrace = await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 2 })
    expect(expiredGrace.status).toBe(409)

    const futureRes = await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 4 })
    expect(futureRes.status).toBe(409)
  })

  it('rejects wrong runner, invalid runner token, non-collector caller, and disabled org', async () => {
    expect((await post({ runnerToken: 'token-b', boxId: 'box-1', epoch: 3 })).status).toBe(403)
    expect((await post({ runnerToken: 'bad', boxId: 'box-1', epoch: 3 })).status).toBe(401)
    expect((await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 3 }, 'user')).status).toBe(403)

    orgPolicy = { mainLogsEnabled: false, execLogsEnabled: false }
    expect((await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 3 })).status).toBe(403)
  })

  it('allows post-destroy tail flush within 5m grace when lastLogRunnerId matches', async () => {
    boxRecord!.runnerId = undefined
    boxRecord!.lastLogRunnerId = 'runner-a'
    boxRecord!.updatedAt = new Date(Date.now() - 30_000)
    expect((await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 3 })).status).toBe(200)

    boxRecord!.updatedAt = new Date(Date.now() - 10 * 60_000)
    expect((await post({ runnerToken: 'token-a', boxId: 'box-1', epoch: 3 })).status).toBe(403)
  })
})
