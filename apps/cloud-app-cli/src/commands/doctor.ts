import {
  checkProject,
  contextFindings,
  MicrocloudError,
  rankFindings,
  type AgentContext,
  type Finding,
} from '@boxlite-ai/cloud-app-shared'
import type { Command } from 'commander'
import type { Api } from '../api.js'
import type { MakeCtx } from '../cli.js'
import type { Ctx } from '../context.js'
import { describe } from '../meta.js'
import { VERSION } from '../version.js'
import { diffMigrations } from './db.js'
import { UPGRADE_BOXLITE, whoamiData, type WhoAmIResult } from './whoami.js'

export interface Check {
  id: string
  status: 'ok' | 'problem' | 'skipped'
  detail: string
}

export interface DoctorReport {
  ok: boolean
  app: string | null
  env: string
  cli: { version: string; latest_version: string | null; update_available?: boolean; update_command?: null }
  /** Worst first; each has a fix. */
  problems: Finding[]
  checks: Check[]
}

class Report {
  constructor(readonly hint: Ctx['hint']) {}

  readonly problems: Finding[] = []
  readonly checks: Check[] = []

  ok(id: string, detail: string): void {
    this.checks.push({ id, status: 'ok', detail })
  }

  skip(id: string, detail: string): void {
    this.checks.push({ id, status: 'skipped', detail })
  }

  problem(id: string, f: Omit<Finding, 'id'> & { id?: string }): void {
    this.checks.push({ id, status: 'problem', detail: f.title })
    this.problems.push({ ...f, id: f.id ?? id })
  }
}

const describeError = (e: unknown): string =>
  e instanceof MicrocloudError ? `${e.code}: ${e.message}` : (e as Error).message

function connectionReady(ctx: Ctx, r: Report): boolean {
  let key: string | undefined
  let url: string | undefined
  try {
    key = ctx.apiKey
    url = ctx.apiUrl
  } catch (e) {
    r.problem('key', {
      severity: 'error',
      title: describeError(e),
      fix: e instanceof MicrocloudError && e.next ? e.next : 'check the selected platform context',
    })
    return false
  }
  if (!key)
    r.problem('api_key', {
      severity: 'error',
      title: 'no API key for this organization',
      fix:
        ctx.mode === 'unified'
          ? 'run `boxlite auth login` for this platform context'
          : ctx.hint(
              'save your organization API key with `BOXLITE_API_URL=<url> BOXLITE_API_KEY=<key> boxlite-app login`',
            ),
    })
  if (!url)
    r.problem('api_url', {
      severity: 'error',
      title: 'BOXLITE_API_URL is not set and .boxlite/link.json has no api_url',
      fix: 'export BOXLITE_API_URL=https://<control plane> from the App prompt',
    })
  return !!key && !!url
}

/** link.json, boxlite.toml, lockfile and secret files: everything that needs no network. */
async function localChecks(ctx: Ctx, r: Report): Promise<Awaited<ReturnType<typeof checkProject>> | null> {
  if (ctx.link) {
    if (
      ctx.env.BOXLITE_API_URL &&
      ctx.link.api_url &&
      ctx.link.api_url.replace(/\/+$/, '') !== ctx.env.BOXLITE_API_URL.replace(/\/+$/, '')
    ) {
      r.problem('link', {
        severity: 'warn',
        title: `.boxlite/link.json points at ${ctx.link.api_url}, BOXLITE_API_URL at ${ctx.env.BOXLITE_API_URL}`,
        fix: ctx.hint(
          'BOXLITE_API_URL wins; if the link is stale, delete .boxlite/link.json and run `boxlite-app init --app <name>`',
        ),
      })
    } else r.ok('link', `.boxlite/link.json → ${ctx.link.app}/${ctx.link.env}`)
  } else r.skip('link', ctx.hint('this directory is not linked; `boxlite-app init --app <name>` links it'))

  let checked: Awaited<ReturnType<typeof checkProject>> | null = null
  try {
    checked = await checkProject(ctx.cwd, ctx.envName)
  } catch (e) {
    r.problem('manifest', {
      severity: 'error',
      title: `cannot read the project: ${describeError(e)}`,
      fix: ctx.hint('run `boxlite-app check` for details'),
    })
    return null
  }
  const missing = checked.result.errors.find((e) => e.rule === 'missing_manifest')
  if (missing) r.skip('manifest', 'no boxlite.toml here')
  else if (!checked.result.ok) {
    const first = checked.result.errors[0]!
    r.problem('manifest', {
      severity: 'error',
      title: `boxlite.toml has ${checked.result.errors.length} error(s); first: ${first.file}${first.line !== undefined ? `:${first.line}` : ''} ${first.message}`,
      fix: ctx.hint('run `boxlite-app check` and fix every error it lists'),
      evidence: checked.result.errors
        .slice(0, 5)
        .map((e) => `${e.file}${e.line !== undefined ? `:${e.line}` : ''}  ${e.rule}  ${e.message}`),
    })
  } else r.ok('manifest', 'boxlite.toml is valid')

  const lock = checked.result.warnings.find((w) => w.rule === 'no_lockfile')
  if (lock)
    r.problem('lockfile', {
      severity: 'warn',
      title: lock.message,
      fix: 'run `npm install` (or your package manager) and keep the lockfile in the project; `npm ci` in the cloud build fails without it',
    })
  else if (checked.manifest) r.ok('lockfile', 'lockfile present')
  for (const w of checked.result.warnings.filter(
    (x) => x.rule === 'secret_file' && !x.message.endsWith('(excluded)'),
  )) {
    r.problem('secret_file', {
      severity: 'warn',
      title: w.message,
      fix: 'add the file to .boxliteignore, and rotate the secret if it was ever deployed',
    })
  }
  return checked
}

async function migrationChecks(
  api: Api,
  checked: Awaited<ReturnType<typeof checkProject>> | null,
  c: AgentContext,
  r: Report,
): Promise<boolean> {
  if (!checked?.manifest?.database || !checked.migrations.length || c.database?.status !== 'ready') return false
  let applied
  try {
    applied = await api.dbApplied()
  } catch (e) {
    r.skip('migrations', `could not read applied migrations: ${describeError(e)}`)
    return false
  }
  const dir = checked.manifest.database.migrations
  const diff = diffMigrations(checked.migrations, applied)
  const changed = diff.filter((m) => m.status === 'changed')
  const pending = diff.filter((m) => m.status === 'pending')
  for (const m of changed)
    r.problem('migrations', {
      id: 'migration_changed',
      severity: 'error',
      title: `${dir}${m.file} was edited after it was applied in #${m.deployment ?? '?'}`,
      fix: r.hint`restore ${dir}${m.file} and put the change in a new file: \`boxlite-app app db migration new <name>\``,
    })
  if (pending.length)
    r.problem('migrations', {
      id: 'pending_migrations',
      severity: 'warn',
      title: `${pending.length} local migration(s) not applied: ${pending.map((m) => m.file).join(', ')}`,
      fix: r.hint('`boxlite-app apply --yes` (or `boxlite-app deploy`) runs them'),
    })
  if (!changed.length && !pending.length) r.ok('migrations', `${diff.length} migration(s) applied, none pending`)
  return true
}

async function reachability(api: Api, c: AgentContext, r: Report): Promise<void> {
  if (!c.live) {
    r.skip('reachable', 'nothing is live yet')
    return
  }
  try {
    const p = await api.probe()
    if (p.reason === 'not_deployed') r.skip('reachable', 'nothing is live yet')
    else if (p.ok) r.ok('reachable', `GET ${p.path} → ${p.status} in ${p.ms} ms`)
    else if (p.starting)
      r.problem('reachable', {
        severity: 'info',
        title: 'the app was asleep and is starting',
        fix: r.hint('rerun `boxlite-app doctor` in 20 s'),
      })
    else
      r.problem('reachable', {
        severity: 'error',
        title: `GET ${p.url} → ${p.status ?? 'no answer'} (${p.reason})`,
        fix:
          p.status === 404
            ? `add a route for ${p.path}, or set health on the exposed [[service]] to a path that returns 200`
            : r.hint(
                '`boxlite-app app logs --level error --since 15m` shows what the app printed; fix it and `boxlite-app deploy`',
              ),
        evidence: p.body_head ? [p.body_head.slice(0, 200)] : undefined,
      })
  } catch (e) {
    r.skip('reachable', `probe failed: ${describeError(e)}`)
  }
}

/** Runs every local and online check; never throws for a failed check, only reports it. */
export async function runDoctor(ctx: Ctx): Promise<DoctorReport> {
  const r = new Report(ctx.hint)
  const ready = connectionReady(ctx, r)
  const checked = await localChecks(ctx, r)
  let who: WhoAmIResult | null = null
  let latest: string | null = null

  if (ready) {
    try {
      who = await whoamiData(ctx)
      latest = who.cli.latest_version
      r.ok(
        'key',
        who.key
          ? `key …${who.key.last4} belongs to organization ${who.organization_id}`
          : `${who.actor} has access to organization ${who.organization_id}`,
      )
    } catch (e) {
      const code = e instanceof MicrocloudError ? e.code : 'internal'
      r.problem('key', {
        severity: 'error',
        title:
          code === 'unauthenticated' && ctx.mode === 'standalone'
            ? 'the control plane does not accept BOXLITE_API_KEY'
            : describeError(e),
        fix:
          code === 'unauthenticated'
            ? ctx.mode === 'unified'
              ? 'run `boxlite auth login` for this platform context'
              : ctx.hint(
                  'save a working organization API key with `BOXLITE_API_URL=<url> BOXLITE_API_KEY=<key> boxlite-app login`',
                )
            : (e instanceof MicrocloudError && e.next) || 'check BOXLITE_API_URL',
      })
    }
  }

  if (who) {
    if (who.cli.update_available)
      r.problem('cli_version', {
        severity: 'warn',
        title: `CLI ${VERSION} is older than ${who.cli.latest_version}`,
        fix: who.cli.update_command ? `\`${who.cli.update_command}\`` : UPGRADE_BOXLITE,
      })
    else r.ok('cli_version', `CLI ${VERSION}${latest ? ` (latest ${latest})` : ''}`)
  }
  if (who?.app) {
    const api = await ctx.appApi()
    let c: AgentContext | null = null
    try {
      c = await api.envContext()
    } catch (e) {
      r.problem('environment', {
        severity: 'error',
        title: `cannot read ${who.app}/${ctx.envName}: ${describeError(e)}`,
        fix: e instanceof MicrocloudError && e.next ? e.next : ctx.hint('`boxlite-app app status`'),
      })
    }
    if (c) {
      const localMigrations = await migrationChecks(api, checked, c, r)
      // The control plane only knows the migrations of its last deployment; the local diff is fresher.
      // An older control plane sends no next_actions of its own; a current one may send none because all were acknowledged.
      const online = (c.next_actions.length || c.acknowledged ? c.next_actions : contextFindings(c)).filter(
        (f) => !(localMigrations && (f.id === 'pending_migrations' || f.id === 'migration_changed')),
      )
      for (const f of online) r.problem(f.id, f)
      if (!online.some((f) => f.id === 'deploy_failed'))
        r.ok(
          'last_deployment',
          c.deployments[0] ? `#${c.deployments[0].number} ${c.deployments[0].status}` : 'no deployments',
        )
      if (!online.some((f) => f.id === 'crash_loop' || f.id === 'service_down'))
        r.ok(
          'services',
          c.services.length ? c.services.map((s) => `${s.name} ${s.state ?? 'not started'}`).join(', ') : 'none yet',
        )
      if (c.database && c.database.status === 'ready')
        r.ok('database', `ready${c.database.branch ? ` (branch ${c.database.branch})` : ''}`)
      if (c.auth.enabled && !online.some((f) => f.id.startsWith('auth_')))
        r.ok('auth', `providers ready: ${c.auth.providers.map((p) => p.name).join(', ')}`)
      r.ok('access', `access ${c.access.level}${c.access.source === 'online' ? ' (online override)' : ''}`)
      await reachability(api, c, r)
    }
  } else if (who) r.skip('online', 'no App is selected; pass --app <name> or link the project')
  else if (ctx.mode === 'unified') r.skip('online', 'online checks require a working platform connection')
  else if (ready) r.skip('online', 'online checks skipped: the control plane did not accept the key')
  else r.skip('online', 'online checks skipped: BOXLITE_API_KEY / BOXLITE_API_URL missing')

  const problems = rankFindings(r.problems)
  return {
    ok: !problems.some((p) => p.severity === 'error'),
    app: who?.app ?? ctx.app ?? null,
    env: ctx.envName,
    cli: {
      version: VERSION,
      latest_version: latest,
      ...(ctx.mode === 'unified' && { update_available: who?.cli.update_available ?? false, update_command: null }),
    },
    problems,
    checks: r.checks,
  }
}

const MARK: Record<string, string> = { error: 'x', warn: '!', info: 'i' }

async function doctor(ctx: Ctx): Promise<void> {
  const report = await runDoctor(ctx)
  ctx.out.data(report)
  ctx.out.line(`Doctor · ${report.app ?? '(no app)'}/${report.env} · CLI ${report.cli.version}`)
  ctx.out.line('')
  if (!report.problems.length) ctx.out.line('No problems found.')
  for (const p of report.problems) {
    ctx.out.line(`${MARK[p.severity]} ${p.severity.padEnd(5)} ${p.title}${p.detail ? ` (${p.detail})` : ''}`)
    ctx.out.line(`        fix: ${p.fix}`)
    for (const e of p.evidence ?? []) ctx.out.line(`        | ${e.slice(0, 240)}`)
  }
  const passed = report.checks.filter((c) => c.status === 'ok')
  if (passed.length) {
    ctx.out.line('')
    ctx.out.line(`Passed: ${passed.map((c) => `${c.id} (${c.detail})`).join('; ')}`)
  }
  const first = report.problems[0]
  if (first) ctx.out.next(first.fix)
}

export function registerDoctor(program: Command, make: MakeCtx): void {
  describe(
    program
      .command('doctor')
      .description('run every local and online check and list the problems, worst first, each with a fix')
      .action(async (_o: unknown, cmd: Command) => doctor(await make(cmd))),
    {
      json: '{ ok: boolean (no error-severity problems), app, env, cli: { version, latest_version, update_available?, update_command? }, problems: { id, severity: "error"|"warn"|"info", title, fix, detail?, evidence? }[], checks: { id, status: "ok"|"problem"|"skipped", detail }[] }',
      exits: [],
      online: true,
      examples: ['boxlite-app doctor', 'boxlite-app doctor --json | jq ".problems[0].fix"'],
    },
  )
}
