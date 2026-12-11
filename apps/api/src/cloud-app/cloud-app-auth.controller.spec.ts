import { INestApplication } from '@nestjs/common'
import { MODULE_METADATA } from '@nestjs/common/constants'
import { Test } from '@nestjs/testing'
import { seconds, ThrottlerModule } from '@nestjs/throttler'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { CloudAppModule } from './cloud-app.module'
import { CloudAppService } from './cloud-app.service'
import { signState } from './engine/enduser/state'

jest.mock('http-proxy-middleware', () => ({ createProxyMiddleware: jest.fn(), fixRequestBody: jest.fn() }))

describe('hosted App browser OAuth routes', () => {
  const organization = '487bcad3-a535-4817-8f48-6209dcd73b41'
  const other = 'be857b59-5405-4a34-a17d-8bfa7aab6bdd'
  const sessionSecret = 'test-state'
  const config = {
    get: (key: string) => ({ cloudApps: { sessionSecret }, 'cloudApps.sessionSecret': sessionSecret })[key],
  }
  const stateFor = (provider: string) =>
    signState(sessionSecret, { organization, app: 'journal', env: 'main', next: '/', provider, vh: 'verifier' })
  const internal = jest.fn(async (_request: Request, _organization: string) => new Response(null, { status: 204 }))
  let app: INestApplication
  let base: string

  beforeEach(async () => {
    internal.mockClear()
    const module = await Test.createTestingModule({
      imports: [ThrottlerModule.forRoot([{ name: 'anonymous', ttl: seconds(60), limit: 2 }])],
      controllers: Reflect.getMetadata(MODULE_METADATA.CONTROLLERS, CloudAppModule),
      providers: [
        { provide: CloudAppService, useValue: { internal } },
        { provide: TypedConfigService, useValue: config },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({ canActivate: () => false })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => false })
      .compile()
    app = module.createNestApplication({ bodyParser: false, rawBody: true })
    useApiBodyParsers(app)
    app.setGlobalPrefix('api')
    await app.listen(0, '127.0.0.1')
    base = await app.getUrl()
  })
  afterEach(() => app?.close())

  it('shares the anonymous request budget across start and both callbacks', async () => {
    expect((await fetch(base + '/api/apps/auth/start?organization=' + organization)).status).toBe(204)
    expect((await fetch(base + '/api/apps/auth/callback/google?state=' + stateFor('google'))).status).toBe(204)
    const response = await fetch(base + '/api/apps/auth/callback/apple', {
      method: 'POST',
      body: new URLSearchParams({ state: stateFor('apple'), code: 'apple-code' }),
    })
    expect(response.status).toBe(429)
    expect(internal).toHaveBeenCalledTimes(2)
  })

  it('uses the requested organization for start and the signed organization for the GET callback', async () => {
    const start = '/api/apps/auth/start?organization=' + organization + '&app=journal'
    const callback = '/api/apps/auth/callback/github?organization=' + other + '&state=' + stateFor('github')
    for (const path of [start, callback]) {
      expect((await fetch(base + path)).status).toBe(204)
      const [request, org] = internal.mock.lastCall!
      const url = new URL(request.url)
      expect([request.method, url.pathname + url.search, org]).toEqual(['GET', path, organization])
    }
  })

  it('forwards the Apple callback form and verifier cookie to the signed organization', async () => {
    const state = stateFor('apple')
    const form = new URLSearchParams({ state, code: 'one+two/three=', organization: other })
    const cookie = 'bxl_pkce_env=verifier'
    const path = '/api/apps/auth/callback/apple'
    const response = await fetch(base + path, { method: 'POST', body: form, headers: { cookie } })
    expect(response.status).toBe(204)
    const [request, org] = internal.mock.lastCall!
    expect([request.method, new URL(request.url).pathname, request.headers.get('cookie'), org]).toEqual([
      'POST',
      path,
      cookie,
      organization,
    ])
    const fields = await request.formData()
    expect([fields.get('state'), fields.get('code')]).toEqual([state, 'one+two/three='])
  })

  it('rejects an invalid organization or unsigned callback before dispatch', async () => {
    for (const path of [
      '/start?organization=invalid',
      '/callback/github?organization=' + organization + '&state=invalid',
    ])
      expect((await fetch(base + '/api/apps/auth' + path)).status).toBe(403)
    expect(internal).not.toHaveBeenCalled()
  })

  it.each([
    ['GET', '/api/apps/auth/'],
    ['POST', '/api/apps/auth/start'],
    ['PUT', '/api/apps/auth/callback/github'],
    ['GET', '/api/internal/apps/auth/start'],
    ['GET', '/api/internal/apps/auth/callback/github'],
    ['POST', '/api/internal/apps/auth/callback/apple'],
  ])('leaves %s %s unmounted', async (method, path) => {
    const query = new URLSearchParams({ organization, state: stateFor(path.split('/').pop()!) })
    expect((await fetch(base + path + '?' + query, { method })).status).toBe(404)
    expect(internal).not.toHaveBeenCalled()
  })
})
