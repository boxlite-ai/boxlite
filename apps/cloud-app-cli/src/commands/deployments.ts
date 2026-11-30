import { classifyFailure, MicrocloudError } from '@boxlite-ai/cloud-app-shared'
import type { Command } from 'commander'
import { download } from './download.js'
import type { Deployment, Timeline } from '../api.js'
import type { MakeCtx } from '../cli.js'
import type { Ctx } from '../context.js'
import { abortOnSigint, followDeployment, TERMINAL_STATUSES } from '../follow.js'
import { describe } from '../meta.js'
import { formatAgo, formatMs, pad, stepLine, table } from '../output.js'
import { parseInteger, readJsonInput, readLocalProject } from './common.js'
import { failureHints, finishDeployment, followPrinter } from './deploy.js'

async function deployments(ctx: Ctx, opts: { limit?: string }): Promise<void> {
  const list = await (
    await ctx.appApi()
  ).listDeployments(opts.limit !== undefined ? parseInteger(opts.limit, '--limit') : undefined)
  ctx.out.data(list)
  if (list.length === 0) {
    ctx.out.line('no deployments')
    ctx.out.next(ctx.hint('`boxlite-app deploy`'))
    return
  }
  const rows = list.map((d) => [
    `#${d.number}`,
    d.kind,
    d.status,
    d.spec_version != null ? `v${d.spec_version}` : '',
    formatAgo(d.created_at),
    d.message ?? '',
  ])
  for (const line of table(rows)) ctx.out.line(line)
  const failed = list[0]?.status === 'failed' ? list[0] : undefined
  if (failed)
    ctx.out.next(ctx.hint`\`boxlite-app app deployment ${failed.number} --logs\` shows why #${failed.number} failed`)
}

/** Diagnosis of a failed deployment for inspection commands (they succeed: the inspection worked). */
async function diagnosisOf(ctx: Ctx, d: Deployment, extraTail: string[] = []) {
  if (d.status !== 'failed' || !d.error) return null
  const local = await readLocalProject(ctx)
  return classifyFailure({
    ...failureHints(local),
    step: d.error.step,
    message: d.error.message,
    log_tail: [...(d.error.log_tail ?? []), ...(d.log_tail ?? []), ...extraTail],
    deployment: d.number,
  })
}

function clock(iso: string | null | undefined): string {
  return iso ? iso.slice(11, 19) : '        '
}

function printTimeline(ctx: Ctx, t: Timeline): void {
  const d = t.deployment
  ctx.out.line(
    `#${d.number}  ${d.kind} · ${d.status}${d.message ? ` · ${d.message}` : ''} · created ${d.created_at ?? ''}`,
  )
  ctx.out.line('')
  ctx.out.line('Steps')
  for (const s of t.steps)
    ctx.out.line(
      `  ${clock(s.started_at)}  ${pad(s.name, 9)} ${pad(s.status, 8)} ${pad(formatMs(s.ms), 7)} ${s.detail ?? ''}`.trimEnd(),
    )
  ctx.out.line('')
  ctx.out.line(`Log (${t.logs.length} lines${t.truncated ? ', oldest dropped' : ''})`)
  for (const l of t.logs)
    ctx.out.line(`  ${clock(l.ts)}  ${pad(l.source, 7)} ${l.level === 'error' ? '! ' : ''}${l.line}`)
  ctx.out.line('')
  ctx.out.line(
    `Status: ${d.status}${d.finished_at ? ` at ${d.finished_at}` : ''}${d.url && d.status === 'live' ? ` · ${d.url}` : ''}`,
  )
}

async function deployment(ctx: Ctx, nText: string, opts: InspectionOptions): Promise<void> {
  const n = parseInteger(nText, 'deployment number')
  const api = await ctx.appApi()
  const exclusive = [
    opts.source !== undefined,
    opts.details,
    opts.events || opts.after !== undefined,
    opts.cancel,
    !!opts.follow || !!opts.logs,
  ].filter(Boolean)
  if (exclusive.length > 1)
    throw new MicrocloudError('usage', 'choose one inspection mode, download, event stream or cancellation')
  if (opts.source !== undefined) return download(ctx, opts.source, () => api.deploymentSource(n))
  if (opts.details) {
    ctx.out.document(await api.appJson('GET', `/deployments/${n}`))
    return
  }
  if (opts.events || opts.after !== undefined) {
    const lastEventId = opts.after === undefined ? undefined : String(parseInteger(opts.after, '--after'))
    const { signal, dispose } = abortOnSigint()
    try {
      for await (const ev of api.deploymentEvents(n, { signal, lastEventId })) {
        const event = { ...ev, data: JSON.parse(ev.data) }
        ctx.out.stream(event)
        ctx.out.line(JSON.stringify(event))
      }
    } catch (err) {
      if (!signal.aborted) throw err
    } finally {
      dispose()
    }
    return
  }
  if (opts.cancel) {
    const d = await api.cancelDeployment(n)
    ctx.out.data(d)
    ctx.out.line(`#${n}  ${d.status ?? 'cancelled'}`)
    ctx.out.next(ctx.hint('`boxlite-app app deployments`'))
    return
  }
  if (opts.logs && !opts.follow) {
    const t = await api.deploymentTimeline(n)
    const diagnosis = await diagnosisOf(
      ctx,
      t.deployment,
      t.logs.slice(-200).map((l) => `${l.ts} [${l.source}] ${l.line}`),
    )
    ctx.out.data({ ...t, diagnosis })
    printTimeline(ctx, t)
    if (diagnosis) {
      ctx.out.line(
        `Cause: ${diagnosis.cause} — ${diagnosis.summary}${diagnosis.file ? ` (${diagnosis.file}${diagnosis.line !== undefined ? `:${diagnosis.line}` : ''})` : ''}`,
      )
      ctx.out.next(diagnosis.fix)
    }
    return
  }

  const d = await api.getDeployment(n)
  if (opts.follow && !TERMINAL_STATUSES.has(d.status)) {
    ctx.out.line(`#${n}  ${d.kind} · ${d.status}${d.message ? ` · ${d.message}` : ''}`)
    const local = await readLocalProject(ctx)
    const printer = followPrinter(ctx, n, local, { verbose: opts.verbose || opts.logs })
    const { signal, dispose } = abortOnSigint()
    try {
      await finishDeployment(ctx, api, await followDeployment(api, n, printer, signal), n, printer, local)
    } finally {
      dispose()
    }
    return
  }

  const diagnosis = await diagnosisOf(ctx, d)
  ctx.out.data({ ...d, diagnosis })
  ctx.out.line(
    `#${n}  ${d.kind} · ${d.status}${d.spec_version != null ? ` · spec v${d.spec_version}` : ''}${d.message ? ` · ${d.message}` : ''}${d.created_at ? ` · ${formatAgo(d.created_at)}` : ''}`,
  )
  for (const s of d.steps ?? [])
    ctx.out.line(
      `  ${stepLine(n, s.name, s.detail ?? '', s.ms, s.status === 'failed' ? 'failed' : undefined)}${s.status !== 'failed' && s.status !== 'done' ? `   ${s.status}` : ''}`,
    )
  if (d.url) ctx.out.line(`  url: ${d.url}`)
  if (d.error) ctx.out.line(`  error: ${d.error.step ? `[${d.error.step}] ` : ''}${d.error.message ?? ''}`)
  if (diagnosis) {
    ctx.out.line(`  cause: ${diagnosis.cause} — ${diagnosis.summary}`)
    for (const e of diagnosis.evidence) ctx.out.line(`    ${e}`)
    ctx.out.next(diagnosis.fix)
  } else if (!TERMINAL_STATUSES.has(d.status)) ctx.out.next(ctx.hint`\`boxlite-app app deployment ${n} --follow\``)
  else ctx.out.next(ctx.hint`\`boxlite-app app deployment ${n} --logs\` for the full timeline`)
}

interface InspectionOptions {
  follow?: boolean
  logs?: boolean
  cancel?: boolean
  verbose?: boolean
  details?: boolean
  source?: string
  events?: boolean
  after?: string
}

interface RollbackOptions {
  withDatabase?: boolean
  message?: string
  idempotencyKey?: string
}

async function rollback(ctx: Ctx, nText: string, opts: RollbackOptions): Promise<void> {
  const to = parseInteger(nText, 'deployment number')
  const app = await ctx.appName()
  if (opts.withDatabase) {
    const ok = await ctx.confirmDestructive({
      action: `roll ${app}/${ctx.envName} back to #${to} and restore its database`,
      destroys: [
        `every database change made after the first migration that followed #${to} (rows written since then are lost)`,
        `the release now serving ${ctx.envName}`,
      ],
      undo: ctx.hint`the current database is kept as Neon branch ${ctx.envName}-before-rollback-<N>; roll forward with \`boxlite-app deploy\``,
    })
    if (!ok) {
      ctx.out.line('cancelled')
      return
    }
  }
  const api = await ctx.appApi()
  const d = await api.createDeployment(
    { kind: 'rollback', to, message: opts.message, ...(opts.withDatabase ? { with_database: true } : {}) },
    opts.idempotencyKey,
  )
  ctx.out.line(`Rollback #${d.number} → release of #${to} started`)
  const printer = followPrinter(ctx, d.number, null)
  const { signal, dispose } = abortOnSigint()
  try {
    await finishDeployment(ctx, api, await followDeployment(api, d.number, printer, signal), d.number, printer)
  } finally {
    dispose()
  }
}

export function registerDeployments(app: Command, make: MakeCtx): void {
  describe(
    app
      .command('submit <file>')
      .description('queue a deploy or apply from its REST request JSON (use - for stdin)')
      .option('--idempotency-key <key>', 'reuse the same key to replay this deployment request')
      .option('-y, --yes', 'confirm an apply request')
      .action(async (file: string, opts: { idempotencyKey?: string }, cmd: Command) => {
        const ctx = await make(cmd)
        const api = await ctx.appApi()
        const body = await readJsonInput(ctx, file)
        if (
          !body ||
          typeof body !== 'object' ||
          !('manifest' in body) ||
          !('kind' in body) ||
          (body.kind !== 'deploy' && body.kind !== 'apply')
        ) {
          throw new MicrocloudError('usage', 'provide a deploy or apply request with its manifest')
        }
        if (
          body.kind === 'apply' &&
          !(await ctx.confirm(`Apply the prepared configuration to ${ctx.appName()}/${ctx.envName}?`, 'apply'))
        )
          return
        const result = await api.createDeployment(
          { ...body, kind: body.kind, manifest: body.manifest },
          opts.idempotencyKey,
        )
        ctx.out.document(result)
      }),
    { json: 'Deployment', exits: [2, 3, 4, 7, 9, 10] },
  )
  describe(
    app
      .command('deployments')
      .description('recent deployments of the environment')
      .option('--limit <n>', 'how many (default 20)')
      .action(async (opts: { limit?: string }, cmd: Command) => deployments(await make(cmd), opts)),
    { json: 'Deployment[] (newest first)', exits: [2, 3], online: true },
  )
  describe(
    app
      .command('deployment <n>')
      .option('--details', 'show the Dashboard release details, complete change set and failure remedy')
      .option('--source <file>', 'save the source tar.gz, or use - for stdout')
      .option('--events', 'stream stored and live deployment events, including their IDs')
      .option('--after <id>', 'start the event stream after this event ID')
      .description(
        'one deployment: steps, error with classified cause; --logs: full timeline with step timestamps and every log line',
      )
      .option('--follow', 'follow a running deployment until it finishes (exit 8 if it fails)')
      .option('--logs', 'full timeline: steps with timestamps and durations, build and start log, final status')
      .option('-v, --verbose', 'with --follow: stream log lines')
      .option('--cancel', 'cancel a queued or building deployment')
      .action(async (n: string, opts: InspectionOptions, cmd: Command) => deployment(await make(cmd), n, opts)),
    {
      json: 'Deployment and diagnosis by default. --logs returns the timeline, logs and diagnosis. --details returns release details including changeSet and failure. --source returns { file, bytes }. --events streams { id, event, data } as NDJSON.',
      exits: [2, 3, 4, 8],
      online: true,
      examples: ['boxlite-app app deployment 7 --logs', 'boxlite-app app deployment 7 --follow'],
    },
  )
  describe(
    app
      .command('rollback <n>')
      .option('-m, --message <text>', 'rollback message')
      .option('--idempotency-key <key>', 'reuse the same key when submitting a rollback again')
      .description('switch the environment back to the release of deployment N (one of the last 3 on the Box)')
      .option(
        '--with-database',
        'also restore the database to its state before the first later migration (destructive)',
      )
      .option('-y, --yes', 'confirm --with-database')
      .action(async (n: string, opts: RollbackOptions, cmd: Command) => rollback(await make(cmd), n, opts)),
    { json: 'Deployment (kind "rollback")', exits: [2, 3, 4, 8, 10], destructive: true, online: true },
  )
}
