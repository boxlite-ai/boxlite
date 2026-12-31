/** Box status as the app proxy sees it (cached 5 s), putting a Box to sleep, and waking a stopped Box once per Box across every API replica. */
import { randomUUID } from 'node:crypto'
import type { Redis } from 'ioredis'
import { isBalanceError } from '../billing'
import { UpstreamError } from '../errors'
import { now } from '../db'
import type { Ctx } from '../ctx'
import { recordLogs } from '../logsink'

/** A wake is not repeated within this window (concurrent requests share it). */
const WAKE_RETRY_MS = 30_000
/** How long a started Box counts as recently woken (probably still booting its supervisor). */
export const RECENTLY_WOKEN_MS = 180_000
/** How long a request waits for a wake another replica is still performing. */
const JOIN_WAIT_MS = 10_000
const JOIN_POLL_MS = 250

/** A wake the organization's balance refused; callers answer with the billing error. */
export type WakeRefusal = 'insufficient_balance'
/** `starting` is only a joiner's answer: another replica's wake is still pending, to be rechecked next request. */
export type WakeOutcome = WakeRefusal | 'failed' | 'started' | 'starting'

export type WakeRecord = { at: number; state: WakeOutcome; owner?: string }
export interface WakeStateStore {
  get(boxId: string): Promise<WakeRecord | null>
  set(boxId: string, record: WakeRecord, ttlMs: number, owner?: string): Promise<void>
  claim(boxId: string, record: WakeRecord, ttlMs: number): Promise<WakeRecord | null>
}

const wakeKey = (boxId: string) => `cloud-app:wake:${boxId}`

// Claim or finish a wake atomically. A slow starter cannot overwrite its successor.
const updateWake = `
local old = redis.call('GET', KEYS[1])
local prior = old and cjson.decode(old)
if ARGV[3] == 'claim' then
  if prior and prior.state ~= 'insufficient_balance' and prior.at > tonumber(ARGV[4]) then return old end
elseif ARGV[3] ~= '' and (not prior or prior.owner ~= ARGV[3]) then return nil end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
return nil`

export class RedisWakeState implements WakeStateStore {
  constructor(private readonly redis: Pick<Redis, 'get' | 'eval'>) {}

  async get(id: string): Promise<WakeRecord | null> {
    const value = await this.redis.get(wakeKey(id))
    return value ? JSON.parse(value) : null
  }

  async set(id: string, record: WakeRecord, ttl: number, owner = ''): Promise<void> {
    await this.redis.eval(updateWake, 1, wakeKey(id), JSON.stringify(record), ttl, owner)
  }

  async claim(id: string, record: WakeRecord, ttl: number): Promise<WakeRecord | null> {
    const old = await this.redis.eval(updateWake, 1, wakeKey(id), JSON.stringify(record), ttl, 'claim', record.at - ttl)
    return typeof old === 'string' ? JSON.parse(old) : null
  }
}

export class BoxWaker {
  private readonly boxStatusCache = new Map<string, { status: string; at: number }>()
  /** In-flight and recent wakes of this process: `done` is the outcome every concurrent request shares. */
  private readonly wakes = new Map<string, { at: number; done: Promise<WakeOutcome> }>()

  constructor(
    private readonly ctx: Omit<Ctx, 'resources' | 'orchestrator' | 'scheduler'>,
    private readonly shared: WakeStateStore | null = null,
  ) {}

  async boxStatus(boxId: string): Promise<string> {
    const hit = this.boxStatusCache.get(boxId)
    if (hit && Date.now() - hit.at < 5_000) return hit.status
    const box = await this.ctx.boxlite.getBox(boxId)
    const status = box?.status ?? 'missing'
    this.boxStatusCache.set(boxId, { status, at: Date.now() })
    return status
  }

  /**
   * Stops a Box and remembers it as stopped. Observation (health probes, the console's polling)
   * only talks to running Boxes, and a request to a stopped Box wakes it, so without this the
   * very next page refresh would wake the Box it just put to sleep.
   */
  async sleep(boxId: string): Promise<void> {
    try {
      await this.ctx.boxlite.stopBox(boxId)
    } catch (err) {
      // Already stopped (BoxLite auto-stops idle Boxes): asleep is what was asked for.
      if (!(err instanceof UpstreamError && err.status === 400 && /not started/i.test(err.message))) throw err
    }
    this.boxStatusCache.set(boxId, { status: 'stopped', at: Date.now() })
  }

  /** A Box this CP just started itself: forget its cached status and count it as recently woken. */
  noteWake(boxId: string): void {
    this.boxStatusCache.delete(boxId)
    this.wakes.set(boxId, { at: Date.now(), done: Promise.resolve('started') })
    void this.shared?.set(boxId, { at: Date.now(), state: 'started' }, RECENTLY_WOKEN_MS).catch(this.unavailable)
  }

  /** True while a Box an API replica woke is probably still booting its supervisor. */
  async recentlyWoken(boxId: string): Promise<boolean> {
    const local = this.wakes.get(boxId)
    if (local && Date.now() - local.at < RECENTLY_WOKEN_MS) return (await local.done) === 'started'
    const record = await this.shared?.get(boxId).catch(this.unavailable)
    return record?.state === 'started' && Date.now() - record.at < RECENTLY_WOKEN_MS
  }

  /**
   * Starts a stopped Box once, however many requests and replicas ask at the same time: the first
   * claimer starts it, everyone else shares its result. A failure (quota, a refused key) is
   * written to the env's `system` log and kept for 30 s, and every request in that window is told
   * `failed` instead of "Starting…" forever; after that the next request tries again. A balance
   * refusal is returned to every waiting request instead, and the next request may retry at once.
   * A wake still running elsewhere after `JOIN_WAIT_MS` is `starting`: its outcome is not this
   * replica's to know, so it is not remembered and the next request asks the shared state again.
   */
  async wake(boxId: string): Promise<WakeOutcome> {
    const local = this.wakes.get(boxId)
    if (local && Date.now() - local.at < WAKE_RETRY_MS) return local.done
    const done = this.startOrJoin(boxId).finally(() => this.boxStatusCache.delete(boxId))
    this.wakes.set(boxId, { at: Date.now(), done })
    try {
      const outcome = await done
      if (outcome !== 'started' && outcome !== 'failed' && this.wakes.get(boxId)?.done === done)
        this.wakes.delete(boxId)
      return outcome
    } catch (error) {
      if (this.wakes.get(boxId)?.done === done) this.wakes.delete(boxId)
      throw error
    }
  }

  private unavailable(error: Error): null {
    console.warn(`[wake] shared state unavailable: ${error.message}`)
    return null
  }

  private async startOrJoin(boxId: string): Promise<WakeOutcome> {
    const claim: WakeRecord = { at: Date.now(), state: 'starting', owner: randomUUID() }
    let live = await this.shared?.claim(boxId, claim, WAKE_RETRY_MS).catch(this.unavailable)
    if (live) {
      const until = Date.now() + JOIN_WAIT_MS
      while (live?.state === 'starting' && Date.now() < until) {
        await new Promise((resolve) => setTimeout(resolve, JOIN_POLL_MS))
        live = await this.shared?.get(boxId).catch(this.unavailable)
      }
      // Timed out, or the record vanished (owner's TTL passed, Redis down): pending, not this replica's result.
      return !live || live.state === 'starting' ? 'starting' : live.state
    }
    let state: Exclude<WakeOutcome, 'starting'> = 'started'
    try {
      await this.ctx.boxlite.startBox(boxId)
    } catch (err) {
      state = isBalanceError(err) ? 'insufficient_balance' : 'failed'
      if (state === 'failed') await this.wakeFailed(boxId, err as Error)
    }
    const ttl = state === 'started' ? RECENTLY_WOKEN_MS : WAKE_RETRY_MS
    await this.shared?.set(boxId, { at: Date.now(), state }, ttl, claim.owner).catch(this.unavailable)
    return state
  }

  private async wakeFailed(boxId: string, err: Error): Promise<void> {
    console.error(`[wake] start ${boxId} failed: ${err.message}`)
    const env = await this.ctx.store.get<{ id: string }>('SELECT id FROM envs WHERE active_box_id = ?', boxId)
    if (env) {
      await recordLogs(this.ctx, env.id, [
        {
          ts: now(),
          source: 'system',
          level: 'error',
          line: `could not start Box ${boxId} for a request: ${err.message}; the next request after 30 s tries again`,
          deployment: null,
        },
      ])
    }
  }
}
