import { ACCESS_LEVELS, MANIFEST_FILE, MicrocloudError } from '@boxlite-ai/cloud-app-shared'
import type { Command } from 'commander'
import { mkdir, readdir, readFile, rename, writeFile } from 'node:fs/promises'
import { basename, join, resolve } from 'node:path'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import * as tar from 'tar'
import type { MakeCtx } from '../cli.js'
import type { Deployment, DomainView, EnvSummary } from '../api.js'
import { writeLink, type Ctx } from '../context.js'
import { describe } from '../meta.js'
import { formatBytes, table } from '../output.js'
import { contextMarkdown } from '../render/context-markdown.js'
import { editToml, ensureTable, specToToml } from '../toml-edit.js'
import { parseInteger } from './common.js'
import { registerCurl } from './curl.js'
import { registerDb } from './db.js'
import { registerDeployments } from './deployments.js'
import { registerDev } from './dev.js'
import { registerEnv } from './env.js'
import { registerLogs } from './logs.js'
import { registerSchedule } from './schedule.js'
import { registerVars } from './vars.js'
import { registerVolume } from './volume.js'
import { registerManagement } from './management.js'
import { registerUploads } from './uploads.js'

async function status(ctx: Ctx): Promise<void> {
  const api = await ctx.appApi()
  const info = await api.getApp()
  const envs = info.envs ?? []
  const current = envs.find((e) => e.name === ctx.envName)
  // `url`, `status` and `access` are the selected environment's (--env, main by default): `url` is the one to hand to the user.
  ctx.out.data({
    ...info,
    env: ctx.envName,
    url: current?.url ?? info.url,
    status: current?.status ?? null,
    access: current?.access ?? null,
  })
  ctx.out.line(`App ${info.name}`)
  const rows = envs.map((e) => {
    const d = e.latest_deployment
    return [
      e.name,
      e.status ?? '',
      e.url ?? '',
      d ? `#${d.number} ${d.status}` : 'no deployments',
      e.spec_version != null ? `spec v${e.spec_version}` : '',
    ]
  })
  for (const line of table(rows, '  ')) ctx.out.line(line)
  const latest = current?.latest_deployment
  if (!latest) ctx.out.next(ctx.hint('`boxlite-app check`, then `boxlite-app deploy -m "first version"`'))
  else if (latest.status === 'failed')
    ctx.out.next(ctx.hint`\`boxlite-app app deployment ${latest.number} --logs\` shows why #${latest.number} failed`)
  else ctx.out.next(ctx.hint('`boxlite-app app context` for services, schema, variables and recent errors'))
}

async function remember(ctx: Ctx, words: string[]): Promise<void> {
  const text = words.join(' ').trim()
  if (!text)
    throw new MicrocloudError(
      'usage',
      'say what to remember',
      ctx.hint('`boxlite-app app remember "the owner wants prices in CNY with no decimals"`'),
    )
  const n = await (await ctx.appApi()).addNote(text)
  ctx.out.data(n)
  ctx.out.line(`kept note ${n.id}: ${n.text}`)
  ctx.out.next(
    ctx.hint('the next session sees it in `boxlite-app app context`; `boxlite-app app recall` lists them all'),
  )
}

async function recall(ctx: Ctx, query: string[], limit?: string): Promise<void> {
  const notes = await (
    await ctx.appApi()
  ).notes(query.join(' ') || undefined, limit === undefined ? undefined : parseInteger(limit, '--limit'))
  ctx.out.data(notes)
  if (!notes.length) {
    ctx.out.line(query.length ? `no note mentions "${query.join(' ')}"` : 'no notes yet')
    ctx.out.next(
      ctx.hint(
        'keep what the next session must know (owner preferences, why the code is as it is): `boxlite-app app remember "<fact>"`',
      ),
    )
    return
  }
  for (const n of notes) ctx.out.line(`${String(n.id).padStart(4)}  ${n.created_at.slice(0, 10)}  ${n.text}`)
}

async function forget(ctx: Ctx, id: string): Promise<void> {
  if (!/^\d+$/.test(id))
    throw new MicrocloudError(
      'usage',
      `"${id}" is not a note id`,
      ctx.hint('`boxlite-app app recall` lists the notes with their ids'),
    )
  const r = await (await ctx.appApi()).forgetNote(Number(id))
  ctx.out.data(r)
  ctx.out.line(`forgot note ${r.forgotten}`)
}

async function domains(ctx: Ctx, action: string | undefined, host: string | undefined): Promise<void> {
  const api = await ctx.appApi()
  const records = (d: DomainView) => d.records.map((r) => `  ${r.type.padEnd(5)} ${r.name}  →  ${r.value}`)
  if (!action) {
    const list = await api.domains()
    ctx.out.data(list)
    if (!list.length) ctx.out.line(`no additional domains on ${ctx.envName}`)
    for (const d of list) ctx.out.line(`${d.host}  ${d.status === 'active' ? 'active' : 'waiting for DNS'}`)
    return
  }
  if (!host)
    throw new MicrocloudError(
      'usage',
      `${action} needs a domain`,
      ctx.hint`\`boxlite-app app domains ${action} shop.example.com\``,
    )
  if (action === 'add') {
    const d = await api.addDomain(host)
    ctx.out.data(d)
    if (d.records.length === 0) {
      ctx.out.line(`${d.host} bound to ${d.env}`)
      return
    }
    ctx.out.line(`${d.host} added to ${d.env}; the user adds these records at their DNS provider:`)
    for (const l of records(d)) ctx.out.line(l)
    ctx.out.next(ctx.hint`once they are in, \`boxlite-app app domains verify ${d.host}\``)
    return
  }
  if (action === 'verify') {
    const d = await api.verifyDomain(host)
    ctx.out.data(d)
    ctx.out.line(`${d.host} verified: it serves ${d.env}`)
    if (d.cname_ok === false)
      ctx.out.next(
        `the CNAME does not point at ${d.records.find((r) => r.type === 'CNAME')?.value ?? 'the platform'} yet${d.cname ? ` (it points at ${d.cname})` : ''}: visitors arrive once it does`,
      )
    return
  }
  if (action === 'rm') {
    const r = await api.removeDomain(host)
    ctx.out.data(r)
    ctx.out.line(`removed ${r.removed}; it no longer serves the app`)
    return
  }
  throw new MicrocloudError(
    'usage',
    `unknown action "${action}"`,
    'use `app domains`, `domains add <host>`, `domains verify <host>` or `domains rm <host>`',
  )
}

async function ack(ctx: Ctx, id: string, reason: string[]): Promise<void> {
  const a = await (await ctx.appApi()).ackFinding(id, reason.join(' '))
  ctx.out.data(a)
  ctx.out.line(`acknowledged ${a.id} in ${ctx.envName}: ${a.reason}`)
  ctx.out.next(
    ctx.hint`it stays out of next_actions while it says the same; \`boxlite-app app unack ${a.id}\` brings it back`,
  )
}

async function unack(ctx: Ctx, id: string): Promise<void> {
  const r = await (await ctx.appApi()).unackFinding(id)
  ctx.out.data(r)
  ctx.out.line(`${r.unacknowledged} is back in next_actions`)
}

async function context(ctx: Ctx, opts: { format?: string }): Promise<void> {
  if (opts.format && opts.format !== 'json' && opts.format !== 'markdown')
    throw new MicrocloudError(
      'usage',
      `--format must be markdown or json (got "${opts.format}")`,
      ctx.hint('use `boxlite-app app context --format markdown` or `--json`'),
    )
  const data = await (await ctx.appApi()).envContext()
  if (ctx.json || opts.format === 'json') {
    if (ctx.json) ctx.out.data(data)
    else ctx.out.raw(JSON.stringify(data, null, 2))
    return
  }
  ctx.out.raw(contextMarkdown(data, ctx.mode))
}

async function services(ctx: Ctx): Promise<void> {
  const list = await (await ctx.appApi()).listServices()
  ctx.out.data(list)
  if (!list.length) {
    ctx.out.line('no services running yet')
    ctx.out.next(ctx.hint('`boxlite-app deploy`'))
    return
  }
  const rows = list.map((s) => [
    s.name,
    s.state,
    s.health ?? '',
    s.restarts !== undefined ? `restarts ${s.restarts}` : '',
    s.last_exit_code != null ? `exit ${s.last_exit_code}` : '',
    s.pid != null ? `pid ${s.pid}` : '',
    s.memory_bytes != null ? `memory ${formatBytes(s.memory_bytes)}` : '',
  ])
  for (const line of table(rows)) ctx.out.line(line)
  const bad = list.find((s) => s.state === 'failed' || (s.restarts ?? 0) > 3 || s.health === 'unhealthy')
  if (bad) ctx.out.next(ctx.hint`\`boxlite-app app logs --source ${bad.name} --level error --since 1h\``)
}

async function restart(ctx: Ctx, service?: string): Promise<void> {
  const api = await ctx.appApi()
  const names = service ? [service] : (await api.listServices()).map((s) => s.name)
  for (const name of names) {
    await api.restartService(name)
    ctx.out.line(`restarted ${name}`)
  }
  ctx.out.data({ restarted: names })
  if (names.length) ctx.out.next(ctx.hint('`boxlite-app app services` to see them come back healthy'))
}

async function access(ctx: Ctx, action?: string, value?: string): Promise<void> {
  const api = await ctx.appApi()
  if (action === undefined) {
    const current = await api.getAccess()
    ctx.out.data(current)
    ctx.out.line(
      `access ${current.access}${(current as { source?: string }).source === 'online' ? ' (set online; overrides boxlite.toml)' : ''}`,
    )
    return
  }
  if (action === 'clear') {
    const updated = await api.setAccess(null)
    ctx.out.data(updated)
    ctx.out.line(`access ${updated.access} (from boxlite.toml)`)
    return
  }
  if (action !== 'set' || !value)
    throw new MicrocloudError(
      'usage',
      'expected `app access`, `app access set private|org|public` or `app access clear`',
      ctx.hint('show it with `boxlite-app app access`'),
    )
  if (!(ACCESS_LEVELS as readonly string[]).includes(value))
    throw new MicrocloudError(
      'usage',
      `access must be one of ${ACCESS_LEVELS.join(', ')} (got "${value}")`,
      ctx.hint('`boxlite-app app access set private`'),
    )
  if (value === 'public') {
    const app = await ctx.appName()
    const ok = await ctx.confirmDestructive({
      action: `make ${app}/${ctx.envName} public`,
      destroys: [
        'the access gate: anyone on the internet with the URL can open the app',
        'sign-in still applies to [auth].protect paths only',
      ],
      undo: ctx.hint('`boxlite-app app access set private`'),
    })
    if (!ok) {
      ctx.out.line('cancelled')
      return
    }
  }
  const updated = await api.setAccess(value)
  // Write the same level into boxlite.toml, so the next deploy matches what is live instead of
  // every later plan reporting an online-only difference.
  const synced = await syncAccessToToml(ctx, value)
  ctx.out.data({ ...updated, toml_updated: synced })
  ctx.out.line(`access ${updated.access ?? value} (live now)${synced ? '; boxlite.toml updated to match' : ''}`)
}

/** Sets `access` (or `[env.<name>].access`) in this directory's boxlite.toml; false when there is none. */
async function syncAccessToToml(ctx: Ctx, value: string): Promise<boolean> {
  const path = join(ctx.cwd, MANIFEST_FILE)
  let source: string
  try {
    source = await readFile(path, 'utf8')
  } catch {
    return false
  }
  const edit = editToml(source, (doc) => {
    if (ctx.envName === 'main') doc.access = value
    else ensureTable(doc, ['env', ctx.envName]).access = value
  })
  await writeFile(path, edit.text)
  if (edit.droppedComments) ctx.out.note('note: boxlite.toml was rewritten; its comments were dropped')
  return true
}

async function pull(ctx: Ctx, requestedVersion?: string): Promise<void> {
  const api = await ctx.appApi()
  const spec = await api.getSpec(
    requestedVersion === undefined ? undefined : parseInteger(requestedVersion, '--spec-version'),
  )
  const path = join(ctx.cwd, MANIFEST_FILE)
  let backedUp = false
  try {
    await readFile(path)
    await rename(path, `${path}.bak`)
    backedUp = true
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code !== 'ENOENT') throw e
  }
  await writeFile(path, specToToml(spec, ctx.mode))
  const version = typeof spec.version === 'number' ? spec.version : undefined
  if (version !== undefined) {
    await writeLink(ctx.cwd, { app: ctx.appName(), env: ctx.envName, api_url: api.baseUrl, base_version: version })
  }
  ctx.out.data({ file: MANIFEST_FILE, version, backup: backedUp ? `${MANIFEST_FILE}.bak` : null })
  ctx.out.line(
    `wrote boxlite.toml from spec v${version ?? '?'}${backedUp ? ' (previous file kept as boxlite.toml.bak, including any [env.*] overrides and comments)' : ''}`,
  )
  ctx.out.next(
    backedUp
      ? ctx.hint('diff boxlite.toml.bak boxlite.toml, re-apply your local edits, then `boxlite-app plan`')
      : ctx.hint('`boxlite-app plan`'),
  )
}

async function exportSpec(ctx: Ctx, version?: string): Promise<void> {
  const spec = await (
    await ctx.appApi()
  ).getSpec(version === undefined ? undefined : parseInteger(version, '--spec-version'))
  if (ctx.json) ctx.out.data(spec)
  else ctx.out.raw(JSON.stringify(spec, null, 2))
}

/**
 * The deployment whose source `clone` downloads by default: the deploy whose release is live (an
 * apply or rollback only reuses a deploy's source, so its newer spec version would not match the
 * boxlite.toml in that source), else the newest deploy that went live once, else the newest one
 * with source at all.
 */
export function defaultCloneSource(env: EnvSummary, deployments: readonly Deployment[]): Deployment | undefined {
  const withSource = deployments.filter((d) => d.snapshot_id && d.kind === 'deploy').sort((a, b) => b.number - a.number)
  const live = env.live_deployment as { number?: number; release?: number | null } | null | undefined
  const liveRelease = live?.release ?? live?.number
  return (
    withSource.find((d) => d.number === liveRelease) ??
    withSource.find((d) => ['live', 'superseded', 'rolled_back'].includes(d.status)) ??
    withSource[0]
  )
}

async function clone(ctx: Ctx, target: string | undefined, opts: { deployment?: string }): Promise<void> {
  const appName = target ?? ctx.appName()
  if (basename(appName) !== appName || ['', '.', '..'].includes(appName))
    throw new MicrocloudError('usage', 'clone requires one App name or ID')
  if (ctx.app && ctx.app !== appName)
    throw new MicrocloudError('invalid_link', `this command selects ${ctx.app}, but clone names ${appName}`)
  const api = ctx.api().scoped(appName, ctx.envName)
  let number = opts.deployment !== undefined ? parseInteger(opts.deployment, '--deployment') : undefined
  const env = await api.getEnv()
  if (number === undefined) {
    const picked = defaultCloneSource(env, await api.listDeployments(100))
    if (!picked)
      throw new MicrocloudError(
        'not_found',
        `${appName}/${ctx.envName} has no deployed source to clone`,
        ctx.hint('start a new project with `boxlite-app init --app <name>`'),
      )
    number = picked.number
  }
  const dest = resolve(ctx.cwd, appName)
  await mkdir(dest, { recursive: true })
  if ((await readdir(dest)).length > 0)
    throw new MicrocloudError(
      'exists',
      `./${appName}/ already exists and is not empty`,
      `clone from another directory, or work in ./${appName}/ directly`,
    )
  const source = await api.deploymentSource(number)
  await pipeline(Readable.from(source), tar.x({ cwd: dest }))
  // The link records the spec this boxlite.toml came from, so later online changes (applies,
  // console edits) show up as a stale base instead of being overwritten by the next deploy.
  const specVersion = (await api.getDeployment(number)).spec_version
  await writeLink(dest, { app: appName, env: ctx.envName, base_version: specVersion ?? 0, api_url: api.baseUrl })
  ctx.out.data({ app: appName, env: ctx.envName, deployment: number, dir: dest })
  ctx.out.line(`cloned ${appName}/${ctx.envName} (deployment #${number}) into ./${appName}/`)
  const behind = specVersion !== undefined && env.spec_version !== undefined && env.spec_version > specVersion
  ctx.out.next(
    behind
      ? ctx.hint`\`cd ${appName}\`; the environment changed online after #${number}, so \`boxlite-app app pull\` first, then \`boxlite-app check\``
      : ctx.hint`cd ${appName} && boxlite-app check`,
  )
}

export function registerApp(app: Command, make: MakeCtx): void {
  describe(
    app
      .command('status')
      .description('environments, URLs and latest deployments')
      .action(async (_o: unknown, cmd: Command) => status(await make(cmd))),
    {
      json: '{ name, created_at, env, url, status, access (all of env), envs: EnvSummary[] }',
      exits: [2, 3, 6],
      online: true,
    },
  )
  describe(
    app
      .command('context')
      .description(
        'everything about the environment: URLs, services, schema, migrations, volumes, sign-in, variables, deployments, errors, next actions',
      )
      .option('--format <fmt>', 'markdown | json', 'markdown')
      .action(async (opts: { format?: string }, cmd: Command) => context(await make(cmd), opts)),
    {
      json: 'AgentContext (see shared/src/agent-context.ts)',
      exits: [2, 3, 6],
      online: true,
      examples: ['boxlite-app app context', 'boxlite-app app context --json | jq .next_actions'],
    },
  )
  registerDeployments(app, make)
  registerLogs(app, make)
  registerCurl(app, make)
  describe(
    app
      .command('services')
      .description('service states, health, restarts')
      .action(async (_o: unknown, cmd: Command) => services(await make(cmd))),
    {
      json: '{ name, state, restarts, last_exit_code, health, pid, memory_bytes }[]',
      exits: [2, 3],
      online: true,
    },
  )
  describe(
    app
      .command('restart [service]')
      .description('restart one service or all of them')
      .action(async (service: string | undefined, _o: unknown, cmd: Command) => restart(await make(cmd), service)),
    { json: '{ restarted: string[] }', exits: [2, 3, 4], online: true },
  )
  describe(
    app
      .command('access [action] [value]')
      .description(
        'show or set who can reach the app: access | access set private|org|public | access clear (back to boxlite.toml)',
      )
      .option('-y, --yes', 'required to set public')
      .action(async (action: string | undefined, value: string | undefined, _o: unknown, cmd: Command) =>
        access(await make(cmd), action, value),
      ),
    {
      json: '{ access: "private"|"org"|"public", source: "manifest"|"online" }',
      exits: [2, 3, 10],
      destructive: true,
      online: true,
      examples: ['boxlite-app app access', 'boxlite-app app access set public --yes'],
    },
  )
  describe(
    app
      .command('domains [action] [host]')
      .description('list, bind, verify or remove an additional domain on the selected environment')
      .action(async (action: string | undefined, host: string | undefined, _o: unknown, cmd: Command) =>
        domains(await make(cmd), action, host),
      ),
    {
      json: 'DomainView[] (list) · DomainView (add, verify) · { removed } (rm)',
      exits: [1, 2, 3, 4],
      online: true,
      examples: [
        'boxlite-app app domains add shop.apps.example.test',
        'boxlite-app app domains verify shop.apps.example.test',
      ],
    },
  )
  describe(
    app
      .command('ack <finding> <reason...>')
      .description(
        'acknowledge an info finding of app context on purpose (e.g. a public site the user asked for); it returns if it changes',
      )
      .action(async (finding: string, reason: string[], _o: unknown, cmd: Command) =>
        ack(await make(cmd), finding, reason),
      ),
    {
      json: '{ id, title, reason, by, at }',
      exits: [1, 2, 3, 4],
      online: true,
      examples: ['boxlite-app app ack public_anonymous "the user asked for a public site"'],
    },
  )
  describe(
    app
      .command('unack <finding>')
      .description('bring an acknowledged finding back into next_actions')
      .action(async (finding: string, _o: unknown, cmd: Command) => unack(await make(cmd), finding)),
    { json: '{ unacknowledged: id }', exits: [2, 3, 4], online: true },
  )
  describe(
    app
      .command('remember <text...>')
      .description(
        'keep a fact or decision for the next session on this App (owner preferences, why the code is as it is); never a secret',
      )
      .action(async (words: string[], _o: unknown, cmd: Command) => remember(await make(cmd), words)),
    {
      json: '{ id, text, by, created_at }',
      exits: [1, 2, 3],
      online: true,
      examples: ['boxlite-app app remember "the owner wants prices in CNY with no decimals"'],
    },
  )
  describe(
    app
      .command('recall [query...]')
      .description('the notes earlier sessions kept, newest first; words filter them')
      .option('--limit <n>', 'maximum number of notes')
      .action(async (query: string[], opts: { limit?: string }, cmd: Command) =>
        recall(await make(cmd), query ?? [], opts.limit),
      ),
    { json: '{ id, text, by, created_at }[]', exits: [2, 3], online: true },
  )
  describe(
    app
      .command('forget <id>')
      .description('remove a note that no longer holds')
      .action(async (id: string, _o: unknown, cmd: Command) => forget(await make(cmd), id)),
    { json: '{ forgotten: id }', exits: [1, 2, 3, 4], online: true },
  )
  describe(
    app
      .command('pull')
      .description('rewrite boxlite.toml from the environment spec (old file kept as boxlite.toml.bak)')
      .option('--spec-version <n>', 'spec version (default: latest)')
      .action(async (opts: { specVersion?: string }, cmd: Command) => pull(await make(cmd), opts.specVersion)),
    {
      json: '{ file: "boxlite.toml", version: number, backup: string | null }',
      exits: [2, 3, 4],
      online: true,
    },
  )
  describe(
    app
      .command('export')
      .description('print the environment spec as JSON')
      .option('--spec-version <n>', 'spec version (default: latest)')
      .action(async (opts: { specVersion?: string }, cmd: Command) => exportSpec(await make(cmd), opts.specVersion)),
    {
      json: 'Spec (contracts §0)',
      exits: [2, 3, 4],
      online: true,
    },
  )
  describe(
    app
      .command('clone [app]')
      .description('download the source of a deployment into ./<app>/ and link it')
      .option(
        '--deployment <n>',
        'deployment number (default: the deploy whose code is live, else the newest deploy with source)',
      )
      .action(async (name: string | undefined, opts: { deployment?: string }, cmd: Command) =>
        clone(await make(cmd), name, opts),
      ),
    { json: '{ app: string, env: string, deployment: number, dir: string }', exits: [2, 3, 4, 5], online: true },
  )

  registerEnv(app, make)
  registerManagement(app, make)
  registerUploads(app, make)
  registerSchedule(app, make)
  registerDb(app, make)
  registerVars(app, make)
  registerVolume(app, make)
  registerDev(app, make)
}
