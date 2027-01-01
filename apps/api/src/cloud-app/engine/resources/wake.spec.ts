import type { Ctx } from '../ctx'
import type { EnvRow, LogLine } from '../db'
import { balanceError } from '../billing'
import { UpstreamError } from '../errors'
import { Resources } from '../resources'
import type { WakeRecord, WakeStateStore } from './wake'

describe('Box sleep, wake and observation', () => {
  afterEach(() => {
    jest.restoreAllMocks()
    jest.useRealTimers()
  })

  function runtime() {
    const env = {
      id: 'main',
      active_box_id: 'box',
      box_url: 'https://box.example.test',
      control_secret: 'control',
      services: JSON.stringify([{ name: 'web', state: 'starting' }]),
    } as EnvRow
    let status = 'running'
    const getBox = jest.fn(async (): Promise<{ id: string; status: string } | null> => ({ id: 'box', status }))
    const startBox = jest.fn(async () => {
      status = 'running'
    })
    const stopBox = jest.fn(async () => {
      status = 'stopped'
    })
    const updateEnv = jest.fn(async (_id, fields: Partial<EnvRow>) => {
      Object.assign(env, fields)
    })
    const appendLogs = jest.fn(async (_id: string, lines: LogLine[]) => lines)
    const services = [{ name: 'web', state: 'running' }]
    const health = jest.fn(async () => ({ services, box: { memory_used_bytes: 100 } }))
    const ctx = {
      boxlite: { getBox, startBox, stopBox },
      supervisor: { health },
      store: { get: async () => env, appendLogs, updateEnv },
      bus: { publish: jest.fn() },
    } as unknown as Ctx
    return { env, ctx, resources: new Resources(ctx), getBox, startBox, stopBox, health, appendLogs, services }
  }

  test('reports cached services while asleep and coalesces concurrent wakes before refreshing health', async () => {
    jest.useFakeTimers({ now: 0 })
    const h = runtime()
    expect(await h.resources.liveServices(h.env)).toMatchObject({
      box: 'running',
      fresh: true,
      services: h.services,
      usage: { memory_used_bytes: 100 },
    })
    expect(await h.resources.boxStatus('box')).toBe('running')
    expect(h.getBox).toHaveBeenCalledTimes(1)
    await h.resources.sleep('box')
    expect(await h.resources.liveServices(h.env)).toEqual({
      box: 'stopped',
      services: h.services,
      fresh: false,
      usage: null,
    })
    expect(h.health).toHaveBeenCalledTimes(1)
    await Promise.all([h.resources.wake('box'), h.resources.wake('box')])
    expect(h.startBox).toHaveBeenCalledTimes(1)
    expect(await h.resources.recentlyWoken('box')).toBe(true)
    expect(await h.resources.boxStatus('box')).toBe('running')
    expect(h.getBox).toHaveBeenCalledTimes(2)
    jest.advanceTimersByTime(180_000)
    expect(await h.resources.recentlyWoken('box')).toBe(false)
    h.health.mockRejectedValueOnce(new Error('not ready'))
    expect(await h.resources.liveServices(h.env)).toEqual({
      box: 'running',
      services: h.services,
      fresh: false,
      usage: null,
    })
  })

  test('retains the failed wake and its system log until another request can retry', async () => {
    jest.useFakeTimers({ now: 0 })
    jest.spyOn(console, 'error').mockImplementation(() => undefined)
    const h = runtime()
    h.startBox.mockRejectedValueOnce(new Error('at capacity'))
    expect(await h.resources.wake('box')).toBe('failed')
    expect(h.appendLogs).toHaveBeenCalledWith(h.env.id, [
      expect.objectContaining({ source: 'system', level: 'error', line: expect.stringContaining('at capacity') }),
    ])
    jest.advanceTimersByTime(29_999)
    expect(await h.resources.wake('box')).toBe('failed')
    expect(h.startBox).toHaveBeenCalledTimes(1)
    jest.advanceTimersByTime(1)
    expect(await h.resources.wake('box')).toBe('started')
    expect(h.startBox).toHaveBeenCalledTimes(2)
    expect(h.appendLogs).toHaveBeenCalledTimes(1)
  })

  test('shares one wake and its result across replicas, and fails open when the shared state is unavailable', async () => {
    jest.useFakeTimers({ now: 0 })
    jest.spyOn(console, 'warn').mockImplementation(() => undefined)
    const records = new Map<string, { record: WakeRecord; ttl: number }>()
    const store: WakeStateStore = {
      get: async (id) => records.get(id)?.record ?? null,
      set: async (id, record, ttl) => void records.set(id, { record, ttl }),
      claim: async (id, record, ttl) => {
        const live = records.get(id)
        if (live && record.at - live.record.at < ttl) return live.record
        records.set(id, { record, ttl })
        return null
      },
    }
    const make = () => {
      const h = runtime()
      return { ...h, resources: new Resources(h.ctx, store) }
    }
    const a = make(),
      b = make()
    expect(await a.resources.wake('box')).toBe('started')
    expect(a.startBox).toHaveBeenCalledTimes(1)
    // Replica B never started the Box itself, yet knows it was just woken.
    expect(await b.resources.recentlyWoken('box')).toBe(true)
    expect(await b.resources.wake('box')).toBe('started')
    expect(b.startBox).not.toHaveBeenCalled()
    a.startBox.mockRejectedValueOnce(new Error('at capacity'))
    jest.advanceTimersByTime(30_000)
    expect(await a.resources.wake('box')).toBe('failed')
    expect(await b.resources.wake('box')).toBe('failed')
    expect(b.startBox).not.toHaveBeenCalled()
    expect(await b.resources.recentlyWoken('box')).toBe(false)
    // Joining a 29-second-old failure must not restart its retry window.
    const late = make()
    jest.advanceTimersByTime(29_000)
    expect(await late.resources.wake('box')).toBe('failed')
    jest.advanceTimersByTime(1_000)
    expect(await a.resources.wake('box')).toBe('started')
    expect(await late.resources.wake('box')).toBe('started')
    expect(late.startBox).not.toHaveBeenCalled()
    // A wake still in progress on another replica is waited for, not repeated.
    jest.advanceTimersByTime(30_000)
    records.set('box', { record: { at: Date.now(), state: 'starting' }, ttl: 30_000 })
    const joining = b.resources.wake('box')
    await jest.advanceTimersByTimeAsync(250)
    records.set('box', { record: { at: Date.now(), state: 'started' }, ttl: 180_000 })
    await jest.advanceTimersByTimeAsync(250)
    expect(await joining).toBe('started')
    expect(b.startBox).not.toHaveBeenCalled()
    // Still starting after the join wait: pending, not cached, so the owner's later failure is seen.
    jest.advanceTimersByTime(30_000)
    records.set('box', { record: { at: Date.now(), state: 'starting' }, ttl: 30_000 })
    const waiting = b.resources.wake('box')
    await jest.advanceTimersByTimeAsync(10_500)
    expect(await waiting).toBe('starting')
    expect(await b.resources.recentlyWoken('box')).toBe(false)
    expect(b.startBox).not.toHaveBeenCalled()
    records.set('box', { record: { at: Date.now(), state: 'failed' }, ttl: 30_000 })
    expect(await b.resources.wake('box')).toBe('failed')
    expect(await b.resources.recentlyWoken('box')).toBe(false)
    // A vanished record is pending too; the next request wakes the Box itself.
    jest.advanceTimersByTime(30_000)
    records.set('box', { record: { at: Date.now(), state: 'starting' }, ttl: 30_000 })
    const orphan = b.resources.wake('box')
    await jest.advanceTimersByTimeAsync(250)
    records.delete('box')
    await jest.advanceTimersByTimeAsync(250)
    expect(await orphan).toBe('starting')
    expect(await b.resources.wake('box')).toBe('started')
    expect(b.startBox).toHaveBeenCalledTimes(1)
    expect(await b.resources.recentlyWoken('box')).toBe(true)
    // Redis down: the process-local wake still happens and is reported as unavailable once.
    const down = make()
    const broken: WakeStateStore = {
      get: async () => {
        throw new Error('ECONNREFUSED')
      },
      set: async () => {
        throw new Error('ECONNREFUSED')
      },
      claim: async () => {
        throw new Error('ECONNREFUSED')
      },
    }
    const local = new Resources(down.ctx, broken)
    expect(await local.wake('box')).toBe('started')
    expect(down.startBox).toHaveBeenCalledTimes(1)
    expect(await local.recentlyWoken('box')).toBe(true)
  })

  test('a silent Redis connection cannot block local wake, completion or readiness', async () => {
    jest.useFakeTimers()
    jest.spyOn(console, 'warn').mockImplementation(() => undefined)
    const h = runtime()
    const silent = () => new Promise<never>(() => undefined)
    const local = new Resources(h.ctx, { claim: silent, get: silent, set: silent })
    const result = Promise.all([local.wake('box'), local.wake('box'), local.recentlyWoken('other')])
    await jest.advanceTimersByTimeAsync(1_000)
    expect(await result).toEqual(['started', 'started', false])
    expect(h.startBox).toHaveBeenCalledTimes(1)
    expect(await local.recentlyWoken('box')).toBe(true)
  })
  test('reports a balance refusal to every waiting request without recording a wake failure', async () => {
    const h = runtime()
    h.startBox.mockRejectedValueOnce(balanceError())
    expect(await Promise.all([h.resources.wake('box'), h.resources.wake('box')])).toEqual([
      'insufficient_balance',
      'insufficient_balance',
    ])
    expect(h.startBox).toHaveBeenCalledTimes(1)
    expect(h.appendLogs).not.toHaveBeenCalled()
    expect(await h.resources.wake('box')).toBe('started')
    expect(h.startBox).toHaveBeenCalledTimes(2)
  })

  test('serves the last known services when the platform loses the Box or health times out', async () => {
    jest.useFakeTimers({ now: 0 })
    const h = runtime()
    const cached = [{ name: 'web', state: 'starting' }]
    h.getBox.mockResolvedValueOnce(null)
    expect(await h.resources.liveServices(h.env)).toEqual({
      box: 'missing',
      services: cached,
      fresh: false,
      usage: null,
    })
    jest.advanceTimersByTime(5_000)
    h.getBox.mockRejectedValueOnce(new Error('runner unavailable'))
    expect(await h.resources.liveServices(h.env)).toMatchObject({ box: 'unknown', services: cached, fresh: false })
    expect(h.health).not.toHaveBeenCalled()
    h.health.mockImplementationOnce(() => new Promise(() => undefined))
    const lookup = h.resources.liveServices(h.env, 15)
    await jest.advanceTimersByTimeAsync(15)
    expect(await lookup).toEqual({ box: 'running', services: cached, fresh: false, usage: null })
    expect(h.startBox).not.toHaveBeenCalled()
  })

  test('an already stopped Box can sleep again and other stop failures reach the caller', async () => {
    const h = runtime()
    h.stopBox.mockRejectedValueOnce(new UpstreamError('box', 400, 'Box is not started'))
    await h.resources.sleep('box')
    expect(await h.resources.boxStatus('box')).toBe('stopped')
    h.stopBox.mockRejectedValueOnce(new UpstreamError('box', 503, 'unavailable'))
    await expect(h.resources.sleep('box')).rejects.toMatchObject({ status: 503 })
  })
})
