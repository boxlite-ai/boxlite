import { ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { Test } from '@nestjs/testing'
import type { AddressInfo } from 'node:net'
import { makeOrganizationService } from '../../../test/organization-service'
import { AuditInterceptor } from '../../audit/interceptors/audit.interceptor'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { ReplayValidationPipe } from '../../common/replay-validation.pipe'
import { OrganizationService } from '../../organization/services/organization.service'
import { AdminOrganizationNativeVmmController } from './organization-native-vmm.controller'

describe('Admin organization Native VMM over HTTP', () => {
  const id = '00000000-0000-4000-8000-000000000001'
  const row = { id, nativeVmmEnabled: false }
  const repository = {
    findOne: jest.fn(async ({ where }) => (where.id === id ? { ...row } : null)),
    update: jest.fn(async (target, changes) => {
      if (target !== id) return { affected: 0 }
      Object.assign(row, changes)
      return { affected: 1 }
    }),
  }
  const redis = { eval: jest.fn(async () => 1) }
  const service = makeOrganizationService(repository, redis)
  const audit = { createLog: jest.fn().mockResolvedValue({ id: 'audit' }), updateLog: jest.fn() }
  let app: INestApplication
  let base: string

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [AdminOrganizationNativeVmmController],
      providers: [
        {
          provide: OrganizationService,
          useValue: {
            findOne: service.findOne.bind(service),
            setNativeVmmEnabled: service.setNativeVmmEnabled.bind(service),
          },
        },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          const request = context.switchToHttp().getRequest()
          const role = request.headers['x-test-role']
          if (!role) throw new UnauthorizedException()
          request.user = {
            role,
            userId: 'actor',
            organizationId: 'other',
            organizationUser: { role: 'owner' },
            apiKey: { permissions: ['write:boxes', 'write:members'] },
          }
          return true
        },
      })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalPipes(new ReplayValidationPipe({ transform: true }))
    app.useGlobalInterceptors(new AuditInterceptor(new Reflector(), audit as never))
    await app.listen(0, '127.0.0.1')
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/admin/organizations`
  })
  afterAll(async () => app?.close())
  beforeEach(() => {
    row.nativeVmmEnabled = false
    jest.clearAllMocks()
  })

  const request = (method: string, body?: unknown, role = 'admin', target = id) =>
    fetch(`${base}/${target}/native-vmm`, {
      method,
      headers: { 'Content-Type': 'application/json', ...(role ? { 'X-Test-Role': role } : {}) },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    })

  it('audits each change against the selected organization and invalidates its access cache', async () => {
    expect(await (await request('GET')).json()).toEqual({ enabled: false })
    for (const enabled of [true, true, false]) {
      const result = await request('PUT', { enabled })
      expect(result.status).toBe(200)
      expect(await result.json()).toEqual({ enabled })
      expect(await (await request('GET')).json()).toEqual({ enabled })
      expect(repository.update).toHaveBeenLastCalledWith(id, { nativeVmmEnabled: enabled })
      expect(redis.eval).toHaveBeenCalledWith(expect.any(String), 2, expect.any(String), `organization:${id}`)
      expect(audit.createLog).toHaveBeenLastCalledWith(
        expect.objectContaining({
          actorId: 'actor',
          organizationId: id,
          action: 'update',
          targetType: 'organization',
          targetId: id,
          metadata: { nativeVmmEnabled: enabled },
        }),
        expect.any(Number),
      )
    }
    expect(redis.eval).toHaveBeenCalledTimes(3)
    expect(audit.createLog).toHaveBeenCalledTimes(3)
  })

  it.each(['', 'user', 'proxy', 'runner', 'health-check'])(
    'denies role "%s" before reading or writing',
    async (role) => {
      expect((await request('GET', undefined, role)).status).toBe(role ? 403 : 401)
      expect((await request('PUT', { enabled: true }, role)).status).toBe(role ? 403 : 401)
      expect(repository.findOne).not.toHaveBeenCalled()
      expect(repository.update).not.toHaveBeenCalled()
    },
  )

  it.each([{}, { enabled: null }, { enabled: 'true' }, { enabled: 1 }, { enabled: true, extra: true }, []])(
    'rejects malformed input %j before saving',
    async (body) => {
      expect((await request('PUT', body)).status).toBe(400)
      expect(repository.update).not.toHaveBeenCalled()
    },
  )

  it.each(['GET', 'PUT'])('distinguishes invalid and unknown organization IDs on %s', async (method) => {
    const body = method === 'PUT' ? { enabled: true } : undefined
    expect((await request(method, body, 'admin', 'invalid')).status).toBe(400)
    expect((await request(method, body, 'admin', '00000000-0000-4000-8000-000000000002')).status).toBe(404)
    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('documents the strict boolean setting for both admin operations', () => {
    const spec = SwaggerModule.createDocument(app, new DocumentBuilder().addBearerAuth().build())
    const path = spec.paths['/api/admin/organizations/{organizationId}/native-vmm']
    const setting = { required: ['enabled'], properties: { enabled: { type: 'boolean' } } }
    expect(path.get.operationId).toBe('adminGetOrganizationNativeVmm')
    expect(path.put.operationId).toBe('adminSetOrganizationNativeVmm')
    expect(path.put.requestBody).toMatchObject({
      content: { 'application/json': { schema: { ...setting, additionalProperties: false } } },
    })
    expect(spec.components.schemas.AdminOrganizationNativeVmm).toMatchObject(setting)
  })
})
