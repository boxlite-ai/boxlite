/// <reference lib="es2024.promise" />
import { Logger } from '@nestjs/common'
import { CloudAppWorker } from './cloud-app-worker'
import { CloudAppService } from './cloud-app.service'
import { TypedConfigService } from '../config/typed-config.service'
import { RedisLockProvider } from '../box/common/redis-lock.provider'

describe('App publication worker', () => {
  const setup = (role = 'worker') => {
    const signal = new AbortController().signal
    const release = jest.fn().mockResolvedValue(undefined)
    const locks = { acquireLease: jest.fn().mockResolvedValue({ signal, release }) }
    const recover = jest.fn().mockResolvedValue(undefined)
    const runQueued = jest.fn().mockResolvedValue(undefined)
    const apps = {
      database: { query: jest.fn().mockResolvedValue([{ env_id: 'env_main', org_id: 'org' }]) },
      context: jest.fn().mockReturnValue({ orchestrator: { recover, runQueued } }),
    }
    const settings = { 'cloudApps.processRole': role, 'cloudApps.publicUrl': 'https://api.example/api/internal/apps' }
    const worker = new CloudAppWorker(
      apps as unknown as CloudAppService,
      { get: (name) => settings[name] } as unknown as TypedConfigService,
      locks as unknown as RedisLockProvider,
    )
    // Keep this test on publication; maintenance has a separate lease.
    Object.assign(worker, { maintenanceAt: Date.now() })
    return { worker, apps, locks, recover, runQueued, release }
  }

  it('never starts a poller in API replicas', () => {
    jest.useFakeTimers()
    const { worker, apps } = setup('api')
    worker.onApplicationBootstrap()
    jest.advanceTimersByTime(10_000)
    expect(apps.database.query).not.toHaveBeenCalled()
    jest.useRealTimers()
  })

  it('recovers and executes persisted work under an environment lease', async () => {
    const { worker, locks, recover, runQueued, release } = setup()
    await worker.tick()
    await worker.onApplicationShutdown()
    expect(locks.acquireLease).toHaveBeenCalledWith('cloud-app:deploy:env_main', 60)
    expect(recover).toHaveBeenCalledWith('env_main')
    expect(runQueued).toHaveBeenCalledWith('env_main', expect.any(AbortSignal))
    expect(release).toHaveBeenCalledTimes(1)
  })

  it('leaves a deployment alone while another worker owns its lease', async () => {
    const { worker, locks, recover, runQueued } = setup()
    locks.acquireLease.mockResolvedValue(null)
    await worker.tick()
    await worker.onApplicationShutdown()
    expect(recover).not.toHaveBeenCalled()
    expect(runQueued).not.toHaveBeenCalled()
  })
})

describe('App worker maintenance', () => {
  afterEach(() => {
    jest.restoreAllMocks()
    jest.useRealTimers()
  })

  it('resumes polling after a database outage and reacquires leases for failed work', async () => {
    jest.useFakeTimers({ now: new Date('2026-01-01') })
    const errors = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    const recover = jest.fn().mockRejectedValueOnce(new Error('store offline')).mockResolvedValue(undefined)
    const runQueued = jest.fn()
    const scheduler = {
      tick: jest.fn().mockRejectedValueOnce(new Error('scheduler offline')).mockResolvedValue(undefined),
    }
    const jobs = [{ env_id: 'main', org_id: 'org' }]
    const query = jest
      .fn(async (sql: string) => (sql.includes('cloud_app.deployments') ? jobs : [{ org_id: 'org' }]))
      .mockRejectedValueOnce(new Error('connection refused'))
    const release = jest.fn().mockResolvedValue(undefined)
    const apps = {
      database: { query },
      context: () => ({ orchestrator: { recover, runQueued }, scheduler, store: { all: async () => [] } }),
    }
    const locks = { acquireLease: async () => ({ signal: new AbortController().signal, release }) }
    const settings = { 'cloudApps.publicUrl': 'https://api.example.test', 'cloudApps.processRole': 'worker' }
    const worker = new CloudAppWorker(apps as never, { get: (key) => settings[key] } as never, locks as never)
    worker.onApplicationBootstrap()
    try {
      await jest.advanceTimersByTimeAsync(4_000)
      expect(errors.mock.calls.map(([message]) => message)).toEqual(
        expect.arrayContaining([
          'App worker polling failed',
          'App deployment worker failed for main',
          'App maintenance failed',
        ]),
      )
      expect(release).toHaveBeenCalledTimes(2)
      expect(runQueued).not.toHaveBeenCalled()
      await jest.advanceTimersByTimeAsync(2_000)
      expect(runQueued).toHaveBeenCalledWith('main', expect.any(AbortSignal))
      await jest.advanceTimersByTimeAsync(28_000)
      expect(scheduler.tick).toHaveBeenCalledTimes(2)
    } finally {
      await worker.onApplicationShutdown()
    }
  })

  it('runs each organization under one maintenance lease per interval and stops polling on shutdown', async () => {
    jest.useFakeTimers({ now: new Date('2026-01-01') })
    const lease = { signal: new AbortController().signal, release: jest.fn().mockResolvedValue(undefined) }
    const locks = { acquireLease: jest.fn(async () => lease) }
    const contexts = new Map(
      ['one', 'two'].map((id) => [
        id,
        {
          scheduler: { tick: jest.fn().mockResolvedValue(undefined) },
          store: { organizationId: id, all: jest.fn().mockResolvedValue([]) },
        },
      ]),
    )
    const apps = {
      database: {
        query: jest.fn(async (sql: string) =>
          sql.includes('cloud_app.deployments') ? [] : [...contexts.keys()].map((org_id) => ({ org_id })),
        ),
      },
      context: (org: string) => contexts.get(org),
    }
    const settings = { 'cloudApps.publicUrl': 'https://api.example.test', 'cloudApps.processRole': 'worker' }
    const worker = new CloudAppWorker(apps as never, { get: (key) => settings[key] } as never, locks as never)
    worker.onApplicationBootstrap()
    await jest.advanceTimersByTimeAsync(2000)
    expect(locks.acquireLease.mock.calls).toEqual([['cloud-app:maintenance', 60]])
    for (const [id, ctx] of contexts) {
      expect(ctx.scheduler.tick).toHaveBeenCalledTimes(1)
      expect(ctx.store.all).toHaveBeenCalledWith(expect.stringContaining('purge_after'), expect.any(String), id, id)
    }
    await jest.advanceTimersByTimeAsync(28_000)
    expect(lease.release).toHaveBeenCalledTimes(1)
    await jest.advanceTimersByTimeAsync(2000)
    expect(lease.release).toHaveBeenCalledTimes(2)
    await worker.onApplicationShutdown()
    const polls = apps.database.query.mock.calls.length
    await jest.advanceTimersByTimeAsync(60000)
    await worker.tick()
    expect(apps.database.query).toHaveBeenCalledTimes(polls)
  })

  it('does not run a second job for an environment while the first is still held', async () => {
    const waiting = Promise.withResolvers<void>()
    const started = Promise.withResolvers<void>()
    const completed = Promise.withResolvers<void>()
    const locks = {
      acquireLease: jest.fn(async (name: string) =>
        name === 'cloud-app:maintenance'
          ? null
          : {
              signal: new AbortController().signal,
              release: async () => completed.resolve(),
            },
      ),
    }
    const runQueued = jest.fn(async () => {
      started.resolve()
      await waiting.promise
    })
    const apps = {
      database: { query: async () => [{ env_id: 'main', org_id: 'org' }] },
      context: () => ({ orchestrator: { recover: async () => undefined, runQueued } }),
    }
    const worker = new CloudAppWorker(apps as never, {} as never, locks as never)
    await worker.tick()
    await started.promise
    await worker.tick()
    expect(runQueued).toHaveBeenCalledTimes(1)
    waiting.resolve()
    await completed.promise
    await worker.onApplicationShutdown()
  })
})
