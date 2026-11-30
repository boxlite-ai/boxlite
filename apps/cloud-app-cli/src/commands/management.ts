import { MicrocloudError } from '@boxlite-ai/cloud-app-shared'
import type { Command } from 'commander'
import { Readable } from 'node:stream'
import type { MakeCtx } from '../cli.js'
import type { Ctx } from '../context.js'
import { describe } from '../meta.js'
import { parseInteger } from './common.js'
import { download } from './download.js'

async function deleteApp(ctx: Ctx, permanent: boolean): Promise<void> {
  const name = ctx.appName()
  const ok = await ctx.confirmDestructive({
    action: permanent ? `permanently delete App ${name}` : `delete App ${name}`,
    destroys: permanent
      ? ['all environments, databases, volumes, stored secrets, deployments and source of this deleted App']
      : ['the running environments and URLs go offline while the App is in the recycle bin'],
    undo: permanent ? 'none' : ctx.hint`restore before retention ends with boxlite-app app restore ${name}`,
  })
  if (!ok) return
  const api = await ctx.appApi()
  if (permanent) await api.purgeApp()
  else await api.deleteApp()
  ctx.out.data({ app: name, deleted: true, permanent })
  ctx.out.line(`${name} ${permanent ? 'permanently deleted' : 'moved to the recycle bin'}`)
}

export function registerList(app: Command, make: MakeCtx): void {
  describe(
    app
      .command('list')
      .alias('ls')
      .description('list Apps in the organization')
      .option('--deleted', 'list Apps in the recycle bin')
      .action(async (opts, cmd: Command) => {
        const ctx = await make(cmd)
        const apps = await ctx.api().listApps(!!opts.deleted)
        ctx.out.data(apps)
        if (!apps.length) ctx.out.line(opts.deleted ? 'no deleted Apps' : 'no Apps')
        for (const entry of apps) ctx.out.line([entry.name, entry.status, entry.url].filter(Boolean).join('  '))
      }),
    { json: 'App summary[], or { name, deletedAt, purgeAfter, environments }[] with --deleted', exits: [2, 5, 6] },
  )
}

export function registerManagement(app: Command, make: MakeCtx): void {
  describe(
    app
      .command('create [name]')
      .description('create the selected App and its main environment')
      .action(async (name: string | undefined, _opts, cmd: Command) => {
        const ctx = await make(cmd, name)
        const result = await (await ctx.appApi()).createApp()
        ctx.out.data(result)
        ctx.out.line(`created App ${ctx.appName()}`)
      }),
    { json: '{ app, prompt }', exits: [2, 3, 4], online: true },
  )
  describe(
    app
      .command('delete [name]')
      .description('move the selected App to the recycle bin')
      .option('--permanent', 'permanently purge this previously deleted App')
      .option('-y, --yes', 'confirm deletion')
      .action(async (name: string | undefined, opts, cmd: Command) =>
        deleteApp(await make(cmd, name), !!opts.permanent),
      ),
    { json: '{ app, deleted, permanent }', exits: [2, 3, 4, 10], destructive: true },
  )
  describe(
    app
      .command('restore [name]')
      .description('restore the selected App from the recycle bin')
      .action(async (name: string | undefined, _opts, cmd: Command) => {
        const ctx = await make(cmd, name)
        ctx.out.data(await (await ctx.appApi()).restoreApp())
        ctx.out.line(`restored App ${ctx.appName()}`)
      }),
    { json: 'App summary', exits: [2, 3, 4] },
  )
  describe(
    app
      .command('view')
      .description('show the Dashboard overview, traffic metrics and runtime of this environment')
      .action(async (_opts, cmd: Command) => {
        const ctx = await make(cmd)
        ctx.out.document(await (await ctx.appApi()).appJson('GET', '/view'))
      }),
    { json: 'App overview' },
  )
  describe(
    app
      .command('activity')
      .description('show operations on this App, newest first')
      .option('--limit <n>', 'maximum entries to return')
      .action(async (opts, cmd: Command) => {
        const ctx = await make(cmd)
        const limit = opts.limit === undefined ? undefined : parseInteger(opts.limit, '--limit')
        ctx.out.document(await (await ctx.appApi()).activity(limit))
      }),
    { json: '{ id, ts, actor, action, env, detail }[]' },
  )
  describe(
    app
      .command('handoff')
      .description('print the handoff prompt for this App and environment')
      .action(async (_opts, cmd: Command) => {
        const ctx = await make(cmd)
        const result = await (await ctx.appApi()).appJson<{ prompt: string }>('GET', '/handoff')
        ctx.out.data(result)
        if (!ctx.json) ctx.out.raw(result.prompt)
      }),
    { json: '{ prompt }' },
  )
  describe(
    app
      .command('sleep')
      .description('put the selected environment to sleep')
      .action(async (_opts, cmd: Command) => {
        const ctx = await make(cmd)
        ctx.out.data(await (await ctx.appApi()).appJson('POST', '/sleep'))
        ctx.out.line(`${ctx.appName()}/${ctx.envName} is asleep`)
      }),
    { json: 'App overview', exits: [2, 3, 4] },
  )
  describe(
    app
      .command('preview')
      .description('download the latest preview JPEG or request a fresh capture')
      .option('-o, --output <file>', 'JPEG destination, or - for stdout')
      .option('--refresh', 'queue a new screenshot')
      .action(async (opts, cmd: Command) => {
        const ctx = await make(cmd)
        const api = await ctx.appApi()
        if (opts.refresh) {
          if (opts.output) throw new MicrocloudError('usage', 'use --output after the new screenshot is ready')
          ctx.out.data(await api.appJson('POST', '/preview'))
          ctx.out.line('preview capture queued')
          return
        }
        await download(ctx, opts.output ?? '-', async () => {
          const res = await api.preview()
          if (!res.body) throw new MicrocloudError('unavailable', 'empty preview response')
          return Readable.fromWeb(res.body as import('node:stream/web').ReadableStream)
        })
      }),
    { json: '{ file, bytes } with -o, or { capturing } with --refresh' },
  )
  describe(
    app
      .command('probe [path]')
      .description('probe the health path or a specific path through the App proxy')
      .action(async (path: string | undefined, _opts, cmd: Command) => {
        const ctx = await make(cmd)
        ctx.out.document(await (await ctx.appApi()).probe(path))
      }),
    { json: '{ url: string | null, path, ok, status, ms, starting, reason, content_type, body_head }' },
  )
}
