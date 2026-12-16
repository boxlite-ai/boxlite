import { principalStorage } from '../platform-principal'
/**
 * `GET /v1/apps/{app}/envs/{env}/db/connect` (WebSocket, API origin only): the CP end of
 * `boxlite app psql --proxy`. The platform authenticates organization credentials. `?write=1`
 * logs in as the database owner, otherwise as boxlite_reader. One WebSocket carries one Postgres
 * connection (session.ts). The database password never leaves the CP.
 *
 * Activity: one row per proxy run (the CLI names it with `X-BoxLite-Proxy-Session`), action
 * `db.proxy`, detail `{role, session, started_at, ended_at, duration_ms, connections, open,
 * statements, refused}`, updated as its connections open and close. A run's writes are
 * serialized; a failing write is logged, never surfaced as an unhandled rejection.
 */
import type { IncomingMessage } from 'node:http'
import type { Duplex } from 'node:stream'
import { bearer, safeEqual } from '../auth'
import type { Ctx } from '../ctx'
import type { AppRow, EnvRow } from '../db'
import { now } from '../db'
import { runSession } from './session'
import { acceptWebSocket, refuseUpgrade } from './websocket'

const PATH = /^\/v1\/apps\/([^/]+)\/envs\/([^/]+)\/db\/connect$/
/** Open proxied connections per env (a local ORM pool is ~10). */
export const MAX_CONNECTIONS_PER_ENV = 20
/** A proxy run's Activity row stops being updated this long after its last connection closed. */
const SESSION_LINGER_MS = 10 * 60_000

interface ProxyRun {
  activityId: number
  started: number
  open: number
  connections: number
  statements: number
  refused: number
  timer?: NodeJS.Timeout
  /** The Activity writes requested so far; the next one waits for these. */
  writes: Promise<unknown>
}

const runs = new Map<string, ProxyRun>()
const openPerEnv = new Map<string, number>()

const error = (code: string, message: string, next: string) => ({ error: { code, message, next } })

async function record(ctx: Ctx, run: ProxyRun, detail: Record<string, unknown>): Promise<void> {
  await ctx.store.run('UPDATE activity SET detail = ? WHERE id = ?', JSON.stringify(detail), run.activityId)
}

/** Opens (or joins) the Activity row of a proxy run and returns the per-connection callbacks. */
function track(ctx: Ctx, app: AppRow, env: EnvRow, actor: string, role: 'reader' | 'owner', session: string) {
  const key = `${app.id}/${env.id}/${actor}/${role}/${session}`
  const envKey = env.id
  const detail = (run: ProxyRun) => ({
    role,
    session,
    started_at: new Date(run.started).toISOString(),
    ended_at: run.open ? null : now(),
    duration_ms: Date.now() - run.started,
    connections: run.connections,
    open: run.open,
    statements: run.statements,
    refused: run.refused,
  })
  /** Writes `state` once the run's earlier states are written; one that fails does not hold back the rest. */
  const write = (run: ProxyRun, state: Record<string, unknown>) => {
    const pending = run.writes.then(() => record(ctx, run, state))
    run.writes = pending.catch(() => undefined)
    return pending
  }
  /** The run this connection opened or joined. */
  let joined: ProxyRun | undefined
  return {
    async onOpen() {
      let run = runs.get(key)
      if (!run) {
        const started = Date.now()
        const created: ProxyRun = {
          activityId: 0,
          started,
          open: 0,
          connections: 0,
          statements: 0,
          refused: 0,
          writes: Promise.resolve(),
        }
        // Registered before anything is awaited: a short session closes before its Activity row exists.
        runs.set(key, created)
        created.writes = (async () => {
          // The insert answers with its own row. Looking the row up afterwards
          // would race another run of this app: each would take the latest one.
          created.activityId = await ctx.store.recordActivity(app.id, env.name, actor, 'db.proxy', {
            role,
            session,
            started_at: new Date(started).toISOString(),
          })
          console.log(`[db-proxy] ${app.name}/${env.name} ${role} session ${session} opened by ${actor}`)
        })().catch((error: unknown) => {
          // Without a row there is nothing to record: the next connection of the run creates one.
          // Connections that joined this run keep updating `activityId` 0, which touches nothing:
          // their session detail is lost with the row.
          if (runs.get(key) === created) runs.delete(key)
          throw error
        })
        run = created
      }
      joined = run
      if (run.timer) clearTimeout(run.timer)
      run.open++
      run.connections++
      await write(run, detail(run))
    },
    async onClose(stats: { statements: number; refused: number }) {
      openPerEnv.set(envKey, Math.max(0, (openPerEnv.get(envKey) ?? 1) - 1))
      const run = joined
      if (!run) return
      run.open--
      run.statements += stats.statements
      run.refused += stats.refused
      try {
        await write(run, detail(run))
      } finally {
        // The linger timer must arm even when the write fails: a throw here
        // would otherwise leak the run entry forever. A prior timer (armed by
        // an earlier close) is cleared before re-arming, and the callback only
        // deletes the run while no connection is left open — a close that
        // overlapped a re-open must not orphan a live run.
        if (run.timer) clearTimeout(run.timer)
        if (!run.open) {
          run.timer = setTimeout(() => {
            if (!run.open && runs.get(key) === run) runs.delete(key)
          }, SESSION_LINGER_MS)
          run.timer.unref()
        }
      }
    },
    /** A connection that never reached the database still frees its slot. */
    release() {
      openPerEnv.set(envKey, Math.max(0, (openPerEnv.get(envKey) ?? 1) - 1))
    },
  }
}

/**
 * Handles the upgrade if it is a db/connect on the API origin; returns null for every other
 * upgrade (the app-origin WebSocket proxy takes those).
 */
export function handleDbConnect(ctx: Ctx, req: IncomingMessage, socket: Duplex, head: Buffer): Promise<void> | null {
  const url = new URL(req.url ?? '/', 'http://cp.local')
  const m = PATH.exec(url.pathname)
  if (!m) return null
  return (async () => {
    const [appName, envName] = [decodeURIComponent(m[1]!), decodeURIComponent(m[2]!)]
    const principal = principalStorage.getStore()
    if (!principal)
      return refuseUpgrade(
        socket,
        401,
        error('unauthenticated', 'platform authentication required', 'authenticate before connecting'),
      )
    const app = (await ctx.store.appByName(appName)) ?? (await ctx.store.appById(appName))
    if (!app || app.deleted_at || app.org_id !== principal.organizationId)
      return refuseUpgrade(socket, 404, error('not_found_app', 'App not found', 'check the selected organization'))
    const actor = principal.actor
    const env = await ctx.store.envByName(app.id, envName)
    if (!env)
      return refuseUpgrade(
        socket,
        404,
        error(
          'not_found_env',
          `no environment "${envName}" in app "${app.name}"`,
          '`boxlite app status` lists the environments',
        ),
      )
    const ownerUrl = env.db_url
    if (!ownerUrl)
      return refuseUpgrade(
        socket,
        404,
        error(
          'not_found',
          `env "${env.name}" has no database`,
          'add [database] to boxlite.toml and run `boxlite app deploy --config-only --yes`',
        ),
      )
    const appdb = ctx.appdb
    if (!appdb.loginUrl)
      return refuseUpgrade(
        socket,
        503,
        error(
          'unavailable',
          'this control plane has no database login for the proxy',
          'tell the user the platform operator must configure the database service',
        ),
      )
    const open = openPerEnv.get(env.id) ?? 0
    if (open >= MAX_CONNECTIONS_PER_ENV)
      return refuseUpgrade(
        socket,
        429,
        error(
          'rate_limited',
          `${MAX_CONNECTIONS_PER_ENV} proxied connections to ${app.name}/${env.name} are open already`,
          'close some (a local connection pool holds several), then reconnect',
        ),
      )
    const ws = acceptWebSocket(req, socket, head)
    if (!ws) return
    openPerEnv.set(env.id, open + 1)
    const write = url.searchParams.get('write') === '1'
    const header = req.headers['x-boxlite-proxy-session']
    const session =
      typeof header === 'string' && /^[A-Za-z0-9-]{8,64}$/.test(header)
        ? header
        : `c-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`
    const role = write ? 'owner' : 'reader'
    const t = track(ctx, app, env, actor, role, session)
    let reached = false
    ws.on('close', () => {
      if (!reached) t.release()
    })
    runSession(ws, {
      appId: app.id,
      write,
      main: env.name === 'main',
      login: (refresh) => appdb.loginUrl!(ownerUrl, write ? 'owner' : 'reader', { refresh }),
      // session.ts fires both without awaiting: a failed Activity write must be logged here,
      // or it reaches Node as an unhandled rejection, which exits the process.
      onOpen: async () => {
        reached = true
        await t
          .onOpen()
          .catch((err: unknown) =>
            console.warn(
              `[db-proxy] ${app.name}/${env.name} ${role} session ${session} opening not recorded: ${(err as Error)?.message ?? err}`,
            ),
          )
      },
      onClose: async (stats) => {
        await t
          .onClose(stats)
          .catch((err: unknown) =>
            console.warn(
              `[db-proxy] ${app.name}/${env.name} ${role} session ${session} closing not recorded: ${(err as Error)?.message ?? err}`,
            ),
          )
      },
    })
  })()
}
