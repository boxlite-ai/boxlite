import { Hono } from 'hono'
import { bearer, newBoxToken, requireAdmin, requireApp, requireBoxToken, sha256hex, type Vars } from './auth'
import { HttpError } from './errors'
import { principalStorage } from './platform-principal'

describe('App bearer credentials', () => {
  it('accepts one token after a case-insensitive scheme', () => {
    expect(bearer('  bEaReR\t  bxt_token  ')).toBe('bxt_token')
  })

  it.each([undefined, 'Bearer ', 'Basic token', 'Bearer first second'])('rejects %s', (header) => {
    expect(bearer(header)).toBeNull()
  })
})

describe('hosted App engine identities', () => {
  const app = { id: 'app-id', name: 'portal', org_id: 'org' }
  const env = { id: 'env-id', app_id: app.id, name: 'main' }
  const principal = { organizationId: 'org', actor: 'user:one', userId: 'one', permissions: ['read:apps'] }
  function endpoints() {
    const store = { appByName: jest.fn(), appById: jest.fn(), envById: jest.fn(), get: jest.fn() }
    const server = new Hono<{ Variables: Vars }>()
    server.onError((error, c) => {
      if (error instanceof HttpError) return c.json(error.toBody(), error.status as 400)
      throw error
    })
    server.get('/apps/:app', requireApp(store as never), (c) => c.json({ app: c.get('app').id, actor: c.get('actor') }))
    server.get('/admin', requireAdmin(), (c) => c.text('ok'))
    server.get('/sv', requireBoxToken(store as never), (c) =>
      c.json({ app: c.get('app').id, env: c.get('env').id, actor: c.get('actor') }),
    )
    return { server, store }
  }

  test('resolves an App by ID under an inherited principal, and by name under the request principal', async () => {
    const { server, store } = endpoints()
    store.appById.mockResolvedValue(app)
    const result = await principalStorage.run(principal, () => server.request('/apps/app-id'))
    expect(await result.json()).toEqual({ app: app.id, actor: principal.actor })
    store.appByName.mockResolvedValue({ ...app, name: 'portal' })
    const supplied = { ...principal, actor: 'key:…1234' }
    expect(await (await server.request('/apps/portal', {}, { platformPrincipal: supplied })).json()).toEqual({
      app: app.id,
      actor: supplied.actor,
    })
    for (const invisible of [
      { ...app, deleted_at: '2026-01-01' },
      { ...app, org_id: 'another' },
    ]) {
      store.appByName.mockResolvedValueOnce(invisible)
      expect((await server.request('/apps/portal', {}, { platformPrincipal: principal })).status).toBe(404)
    }
    expect((await server.request('/apps/portal')).status).toBe(401)
    expect((await server.request('/admin')).status).toBe(401)
    expect((await principalStorage.run(principal, () => server.request('/admin'))).status).toBe(200)
  })

  test('binds the supervisor actor to the token environment and rejects unresolved token ownership', async () => {
    const { server, store } = endpoints()
    const token = newBoxToken()
    const req = () => server.request('/sv', { headers: { authorization: 'Bearer ' + token } })
    expect((await server.request('/sv')).status).toBe(401)
    expect((await req()).status).toBe(401)
    expect(store.get).toHaveBeenCalledWith(expect.stringContaining('revoked_at IS NULL'), sha256hex(token))
    store.get.mockResolvedValue({ env_id: env.id })
    expect((await req()).status).toBe(401)
    store.envById.mockResolvedValue(env)
    expect((await req()).status).toBe(401)
    store.appById.mockResolvedValue(app)
    expect(await (await req()).json()).toEqual({ app: app.id, env: env.id, actor: 'supervisor' })
  })
})
