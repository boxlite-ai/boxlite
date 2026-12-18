import { ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { AddressInfo } from 'node:net'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { OrganizationService } from '../../organization/services/organization.service'
import { AdminOrganizationRuntimeLogsController } from './organization-runtime-logs.controller'

describe('Admin organization runtime logs HTTP boundary', () => {
  let app: INestApplication
  const id = '00000000-0000-4000-8000-000000000001'
  const organization = { id, mainLogsEnabled: false, execLogsEnabled: false }
  const service = {
    findOne: jest.fn(async (value) => (value === id ? organization : null)),
    setRuntimeLogsPolicy: jest.fn(async (_id, next) => {
      const before = {
        mainLogsEnabled: organization.mainLogsEnabled,
        execLogsEnabled: organization.execLogsEnabled,
      }
      organization.mainLogsEnabled = next.mainLogsEnabled
      organization.execLogsEnabled = next.execLogsEnabled
      return { before, after: { ...next } }
    }),
  }
  let base: string

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [AdminOrganizationRuntimeLogsController],
      providers: [{ provide: OrganizationService, useValue: service }],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          const request = context.switchToHttp().getRequest()
          const role = request.headers['x-test-role']
          if (!role) throw new UnauthorizedException()
          request.user = {
            role,
            organizationId: id,
            organizationUser: { role: 'owner' },
            apiKey: { permissions: ['write:boxes', 'write:members'] },
          }
          return true
        },
      })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0)
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/admin/organizations`
  })

  afterAll(async () => app?.close())

  beforeEach(() => {
    organization.mainLogsEnabled = false
    organization.execLogsEnabled = false
    service.setRuntimeLogsPolicy.mockClear()
  })

  const request = (method: string, body?: unknown, role: string | undefined = 'admin', selectedId = id) =>
    fetch(`${base}/${selectedId}/runtime-logs`, {
      method,
      headers: { 'Content-Type': 'application/json', ...(role ? { 'x-test-role': role } : {}) },
      ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
    })

  it('defaults both flags to false and supports all four combinations for admin', async () => {
    expect(await (await request('GET')).json()).toEqual({ mainLogsEnabled: false, execLogsEnabled: false })
    for (const combo of [
      { mainLogsEnabled: true, execLogsEnabled: false },
      { mainLogsEnabled: false, execLogsEnabled: true },
      { mainLogsEnabled: true, execLogsEnabled: true },
      { mainLogsEnabled: false, execLogsEnabled: false },
    ]) {
      const result = await request('PUT', combo)
      expect(result.status).toBe(200)
      expect(await result.json()).toEqual(combo)
      expect(await (await request('GET')).json()).toEqual(combo)
    }
  })

  it.each(['user', 'proxy', 'runner', 'health-check'])(
    'denies %s read and write without changing runtime logs policy',
    async (role) => {
      for (const method of ['GET', 'PUT']) {
        expect(
          (
            await request(
              method,
              method === 'PUT' ? { mainLogsEnabled: true, execLogsEnabled: false } : undefined,
              role,
            )
          ).status,
        ).toBe(403)
      }
      expect(service.setRuntimeLogsPolicy).not.toHaveBeenCalled()
    },
  )

  it('denies unauthenticated requests', async () => {
    expect((await request('PUT', { mainLogsEnabled: true, execLogsEnabled: false }, '')).status).toBe(401)
    expect(service.setRuntimeLogsPolicy).not.toHaveBeenCalled()
  })

  it.each([
    {},
    { mainLogsEnabled: true },
    { execLogsEnabled: true },
    { mainLogsEnabled: 'true', execLogsEnabled: false },
    { mainLogsEnabled: true, execLogsEnabled: false, extra: true },
  ])('rejects malformed payload %j', async (body) => {
    expect((await request('PUT', body)).status).toBe(400)
    expect(service.setRuntimeLogsPolicy).not.toHaveBeenCalled()
  })

  it('validates UUIDs and returns 404 for unknown organization', async () => {
    expect((await request('GET', undefined, 'admin', 'not-a-uuid')).status).toBe(400)
    expect((await request('GET', undefined, 'admin', '00000000-0000-4000-8000-000000000002')).status).toBe(404)
  })

  it('exports strict OpenAPI schema for admin runtime logs', () => {
    const spec = SwaggerModule.createDocument(app, new DocumentBuilder().addBearerAuth().build())
    const path = spec.paths['/api/admin/organizations/{organizationId}/runtime-logs']
    expect(path.put.requestBody).toMatchObject({
      content: { 'application/json': { schema: { additionalProperties: false } } },
    })
    expect(path.get.operationId).toBe('adminGetOrganizationRuntimeLogs')
    expect(path.put.operationId).toBe('adminSetOrganizationRuntimeLogs')
  })
})
