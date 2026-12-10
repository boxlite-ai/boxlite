import { setTimeout as wait } from 'node:timers/promises'
import { createCloudAppStore } from '../../../test/cloud-app-store'
import type { Ctx } from './ctx'
import { EventBus } from './events'
import {
  capturePreview,
  dropPreview,
  previewAttempt,
  previewImage,
  previewMeta,
  refreshPreviewIfStale,
} from './preview'

const mockLaunch = jest.fn()
jest.mock('playwright-core', () => ({ chromium: { launch: (...args: unknown[]) => mockLaunch(...args) } }))
const describePostgres = process.env.DB_HOST ? describe : describe.skip
jest.setTimeout(30000)

describePostgres('Hosted App dashboard previews', () => {
  let fixture: Awaited<ReturnType<typeof createCloudAppStore>>
  let ctx: Ctx
  const image = Buffer.from([0xff, 0xd8, 0xff, 0xd9])
  const origin = 'https://journal.example.test'
  const response = (headers: Record<string, string> = {}, status = 200) => ({
    headers: () => headers,
    status: () => status,
  })
  const page = {
    goto: jest.fn(),
    reload: jest.fn(),
    waitForTimeout: jest.fn(),
    waitForLoadState: jest.fn(),
    screenshot: jest.fn(),
  }
  const browser = { newPage: jest.fn(async () => page), close: jest.fn(async () => undefined) }
  const resources = { effectiveAccess: jest.fn(async () => 'public'), appUrl: jest.fn(async () => origin) }
  const config = { chromiumPath: 'test-browser' }

  beforeAll(async () => {
    fixture = await createCloudAppStore()
    ctx = { store: fixture.store, config, resources, bus: new EventBus() } as unknown as Ctx
    await fixture.store.run(
      'INSERT INTO apps (id,name,created_at,org_id) VALUES (?,?,?,?)',
      'app',
      'journal',
      new Date().toISOString(),
      fixture.organizationId,
    )
  })
  afterAll(async () => fixture?.close())

  beforeEach(() => {
    jest.clearAllMocks()
    page.goto.mockResolvedValue(response())
    page.reload.mockResolvedValue(response())
    page.waitForLoadState.mockResolvedValue(undefined)
    page.waitForTimeout.mockResolvedValue(undefined)
    page.screenshot.mockResolvedValue(image)
    mockLaunch.mockResolvedValue(browser)
  })
  afterEach(() => jest.restoreAllMocks())

  async function environment(name: string) {
    await fixture.store.run(
      'INSERT INTO envs (id,app_id,name,created_at,forward_secret,control_secret,public_url) VALUES (?,?,?,?,?,?,?)',
      name,
      'app',
      name,
      new Date().toISOString(),
      'forward',
      'control',
      origin,
    )
    return (await fixture.store.envById(name))!
  }
  async function finish(id: string) {
    const deadline = AbortSignal.timeout(10000)
    while (previewAttempt(id)?.taking) await wait(15, undefined, { signal: deadline })
    return previewAttempt(id)?.failed
  }

  it('leaves screenshots disabled without a configured browser and ignores a removed environment', async () => {
    const info = jest.spyOn(console, 'log').mockImplementation(() => undefined)
    const offline = { ...ctx, config: { ...ctx.config, chromiumPath: '' } }
    capturePreview(offline, 'app', 'offline', 1)
    capturePreview(offline, 'app', 'offline', 1)
    expect(previewAttempt('offline')).toBeNull()
    expect(info).toHaveBeenCalledTimes(1)
    capturePreview(ctx, 'app', 'removed', 1)
    expect(await finish('removed')).toBeUndefined()
    expect(mockLaunch).not.toHaveBeenCalled()
  })

  it('captures an awake environment only once, waits through startup, and keeps a fresh image', async () => {
    const env = await environment('public')
    const app = (await fixture.store.appById('app'))!
    env.live_deployment = 3
    env.active_box_id = 'box'
    await refreshPreviewIfStale(ctx, app, env, 'stopped')
    expect(mockLaunch).not.toHaveBeenCalled()
    expect(await previewMeta(ctx, env.id)).toBeNull()
    page.goto.mockResolvedValueOnce(response({ 'x-boxlite-starting': '1' }))
    page.waitForLoadState.mockRejectedValueOnce(new Error('page keeps polling'))
    await refreshPreviewIfStale(ctx, app, env, 'running')
    capturePreview(ctx, app.id, env.id, 3)
    expect(previewAttempt(env.id)?.taking).toBe(true)
    expect(await finish(env.id)).toBeUndefined()
    expect(mockLaunch).toHaveBeenCalledTimes(1)
    expect(page.goto).toHaveBeenCalledWith(origin + '/', expect.anything())
    expect(page.reload).toHaveBeenCalledTimes(1)
    expect(browser.close).toHaveBeenCalledTimes(1)
    expect(await previewImage(ctx, env.id)).toEqual(image)
    expect(await previewMeta(ctx, env.id)).toMatchObject({ deployment: 3 })
    await refreshPreviewIfStale(ctx, app, env, 'running')
    expect(mockLaunch).toHaveBeenCalledTimes(1)
    await dropPreview(ctx, env.id)
    expect(await previewImage(ctx, env.id)).toBeNull()
  })

  it('opens a private App using an environment-scoped one-time ticket', async () => {
    const env = await environment('private')
    resources.effectiveAccess.mockResolvedValueOnce('private')
    capturePreview(ctx, 'app', env.id, 2)
    expect(await finish(env.id)).toBeUndefined()
    expect(page.goto.mock.calls[0][0]).toMatch(/^https:\/\/journal\.example\.test\/\.boxlite\/open\?t=/)
    expect(await fixture.store.get('SELECT next, created_by FROM open_tickets WHERE env_id = ?', env.id)).toEqual({
      next: '/',
      created_by: 'system',
    })
  })

  it.each([
    ['timeout', 'Timeout 60000ms exceeded', 'the site took longer than 60 s to load'],
    ['offline', 'net::ERR_CONNECTION_REFUSED', 'the site could not be reached'],
    ['starting', 'the app was still starting', 'the site was still starting'],
    ['platform', '503', 'the site showed a 503 page instead of the app'],
  ])('preserves the last image and records the reason for a %s failure', async (name, error, reason) => {
    const env = await environment(name)
    await fixture.store.run(
      'INSERT INTO previews (env_id,captured_at,deployment,image) VALUES (?,?,?,?)',
      env.id,
      new Date(0).toISOString(),
      1,
      image,
    )
    if (name === 'platform') page.goto.mockResolvedValueOnce(response({ 'x-boxlite-page': 'error' }, 503))
    else if (name === 'starting') {
      let current = Date.now()
      jest.spyOn(Date, 'now').mockImplementation(() => current)
      page.goto.mockResolvedValueOnce(response({ 'x-boxlite-starting': '1' }))
      page.reload.mockResolvedValue(response({ 'x-boxlite-starting': '1' }))
      page.waitForTimeout.mockImplementation((ms: number) => {
        current += ms
      })
    } else page.goto.mockRejectedValueOnce(new Error(error))
    capturePreview(ctx, 'app', env.id, 2)
    expect(await finish(env.id)).toMatchObject({ reason })
    expect(await previewMeta(ctx, env.id)).toMatchObject({ deployment: 1 })
    expect((await fixture.store.logs(env.id, {}))[0]).toMatchObject({
      level: 'warn',
      deployment: 2,
      line: expect.stringContaining(reason),
    })
    expect(page.screenshot).not.toHaveBeenCalled()
    expect(browser.close).toHaveBeenCalledTimes(1)
  })
})
