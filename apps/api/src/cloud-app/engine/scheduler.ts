import { balanceError } from './billing'
import { Cron } from 'croner'
import type { AppRow, EnvRow } from './db'
import { now } from './db'
import type { Ctx } from './ctx'
import { fail } from './errors'
import { recordLogs } from './logsink'
import { forward } from './proxy/forward'

/** A run that has not answered by then is recorded as failed (504) and retried at its next time. */
const SCHEDULE_TIMEOUT_MS = 30_000

export interface ScheduleRun {
  name: string
  status: number
  ms: number
  starting: boolean
}

/**
 * Runs `[[schedule]]` entries. Each run is a POST to `<target path>` sent through the same code path
 * as visitor traffic (`forward`), so a stopped Box is woken first. While the Box is still starting
 * the run is retried on the next tick; missed runs are not replayed (at most one run per tick).
 */
export class Scheduler {
  private timer: NodeJS.Timeout | null = null
  private running = false

  constructor(private readonly ctx: Ctx) {}

  start(intervalMs = 30_000): void {
    this.timer = setInterval(async () => void (await this.tick()), intervalMs)
    this.timer.unref()
  }

  stop(): void {
    if (this.timer) clearInterval(this.timer)
    this.timer = null
  }

  async tick(at = new Date()): Promise<void> {
    if (this.running) return
    this.running = true
    try {
      const { store, resources } = this.ctx
      // Due runs go out together: one slow app must not hold back every other app's schedule.
      const due: Promise<unknown>[] = []
      for (const env of await store.all<EnvRow>(
        'SELECT e.* FROM envs e JOIN apps a ON a.id = e.app_id WHERE e.live_deployment IS NOT NULL AND (?::uuid IS NULL OR a.org_id = ?::uuid)',
        store.organizationId ?? null,
        store.organizationId ?? null,
      )) {
        const app = await store.appById(env.app_id)
        const spec = await resources.currentSpec(env)
        if (!app || app.deleted_at || !spec?.schedules.length) continue
        const live = await store.deployment(env.id, env.live_deployment!)
        for (const s of spec.schedules) {
          const row = await store.get<{ last_run: string }>(
            'SELECT last_run FROM schedule_runs WHERE env_id = ? AND name = ?',
            env.id,
            s.name,
          )
          const since = new Date(row?.last_run ?? live?.live_at ?? at.toISOString())
          let next: Date | null
          try {
            next = new Cron(s.cron, { paused: true, timezone: 'UTC' }).nextRun(since)
          } catch {
            continue
          }
          if (next && next <= at) {
            due.push(
              this.run(app, env, s.name).catch((err) =>
                console.error(`[scheduler] ${app.name}/${env.name}/${s.name}: ${(err as Error).message}`),
              ),
            )
          }
        }
      }
      await Promise.all(due)
    } finally {
      this.running = false
    }
  }

  async run(app: AppRow, env: EnvRow, name: string): Promise<ScheduleRun> {
    const { store, resources } = this.ctx
    const spec = await resources.currentSpec(env)
    const sched = spec?.schedules.find((s) => s.name === name)
    if (!sched) throw fail('not_found', `no schedule "${name}" in the live spec`)
    const path = sched.target.slice(sched.target.indexOf(':') + 1) || '/'
    const started = Date.now()
    // X-Forwarded-Host/Proto default to the env's own origin (BOXLITE_APP_URL).
    const res = await forward(this.ctx, app, env, {
      method: 'POST',
      path: path.startsWith('/') ? path : '/' + path,
      headers: new Headers({ 'x-boxlite-schedule': name, 'user-agent': 'boxlite-scheduler' }),
      body: null,
      timeoutMs: SCHEDULE_TIMEOUT_MS,
    })
    await res.body?.cancel().catch(() => undefined)
    const ms = Date.now() - started
    const starting = res.headers.get('x-boxlite-starting') === '1'
    const denied =
      res.status === 403 && res.headers.get('x-boxlite-error-code') === 'insufficient_balance' ? balanceError() : null
    const line = denied
      ? `${name}: ${denied.code} ${denied.message}`
      : starting
        ? `${name}: Box is starting, will retry`
        : `${name}: POST ${path} → ${res.status} in ${ms} ms`
    await recordLogs(this.ctx, env.id, [
      {
        ts: now(),
        source: 'schedule',
        level: res.status >= 400 && !starting ? 'error' : 'info',
        line,
        deployment: env.live_deployment,
      },
    ])
    if (!starting) {
      await store.run(
        'INSERT INTO schedule_runs (env_id, name, last_run, last_status) VALUES (?, ?, ?, ?) ON CONFLICT(env_id, name) DO UPDATE SET last_run = excluded.last_run, last_status = excluded.last_status',
        env.id,
        name,
        now(),
        res.status,
      )
    }
    if (denied) throw denied
    return { name, status: res.status, ms, starting }
  }
}
